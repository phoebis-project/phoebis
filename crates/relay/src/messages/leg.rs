//! One selected account's leg of a request.

use std::collections::BTreeSet;

use axum::response::Response;
use bytes::Bytes;
use phoebis_bus::{DiagnosticsSource, Kind};
use phoebis_routing::{
    AccountTicket, ConversationLookup, CreditAccount, PredecessorQuery, Selection, MAIN_AGENT,
};
use phoebis_store::{AccountKind, AccountRow};
use phoebis_transport::pool::PoolKey;
use phoebis_transport::request::RawRequest;
use phoebis_transport::response::lists;
use tokio_util::sync::CancellationToken;

use super::credential::NoCredential;
use super::guards::{ending, EndGuard, HeadGuard, REFUSED, TRANSPORT_ERROR};
use super::respond::{Next, Responding};
use super::stamp::{PrevReqSource, RestoreContext};
use super::{Admitted, ProbeObstacle, Relay, LOG_TARGET};
use crate::billing::Restore;
use crate::body::{AccountUuidEdit, EXTENDED_TTL_BETA};
use crate::dispatch::{self, until_canceled, AttemptFailure};
use crate::errors::{relay_failure, ACCOUNT_CANCELED, UPSTREAM_UNREACHABLE};
use crate::exhaustion::pool_moved_failure;
use crate::headers::{outbound_headers, CredentialKind};
use crate::memory::{uuid_v4, Injected, Previous};
use crate::stream::Checkin;
use crate::{edit_body, BodyEdits, CacheTtl, NativeEdit, RelayError, TtlBranch, UpstreamGzip};

/// One leg's edited body and the build's reports on it, which each pass of the leg reads.
struct LegBody {
    body: Bytes,
    /// What the body editor restored.
    restored: Vec<Injected>,
    /// The beta items the build asks the header builder to add.
    betas: Vec<Injected>,
    /// The TTL the build coupled the body to, `None` off the policy.
    ttl: Option<CacheTtl>,
    /// The `cc_prev_req` value the restoration wrote into the line, `None` where it wrote none.
    prev_req: Option<String>,
}

type Built = Result<LegBody, RelayError>;

/// The glue between what admission recorded and what this leg actually sends: builds a `Restore` from the
/// context every account shares, the `cc_prev_req` value of the admission's source (this leg's previous-request lookup
/// for an inference, the marker's value for a probe), and the fields the account has refused, so `Restore::skip`
/// mirrors the same set `NativeEdit::diagnostics` is gated on.
fn restore_with<'a>(
    restore: &'a Option<RestoreContext>,
    previous: &'a Previous,
    skip: &BTreeSet<Injected>,
) -> Option<Restore<'a>> {
    restore.as_ref().map(|r| Restore {
        prompt_id: r.prompt_id.as_deref(),
        prev_req: match &r.prev_req {
            PrevReqSource::Memory => previous.request_id.as_deref(),
            PrevReqSource::Kept(id) => Some(id.as_str()),
            PrevReqSource::Off => None,
        },
        skip: skip.iter().copied().collect(),
    })
}

/// The source of a member or a beta on one pass. The router's half is read first, since the head a pass built lists a
/// beta the router added as well as one the client sent.
fn source_of(client: bool, router: bool) -> Option<DiagnosticsSource> {
    if router {
        Some(DiagnosticsSource::Router)
    } else if client {
        Some(DiagnosticsSource::Client)
    } else {
        None
    }
}

/// The wire value a coupled TTL dispatches as, for the bus and the outcome; `None` when the body went as sent.
fn cache_ttl_ms(ttl: Option<CacheTtl>) -> Option<i64> {
    ttl.map(CacheTtl::ms)
}

/// Whether the account pays for a cache write, which selects the cache TTL policy's metered set: an api_key account,
/// a usage-based seat and an account in overage do.
fn pays_for_writes(kind: AccountKind, usage_based: bool, in_overage: bool) -> bool {
    in_overage || usage_based || kind == AccountKind::ApiKey
}

/// What each build of one leg's body reads, the same for the first build and for the one of a strip retry.
struct LegBuild<'a> {
    account: &'a AccountRow,
    admitted: &'a Admitted<'a>,
    cut_credit_token: bool,
    relay: &'a Relay,
    selection: &'a Selection,
    usage_based: bool,
    uuid_edit: AccountUuidEdit<'a>,
}

impl LegBuild<'_> {
    /// The body for this leg and what the editor added to it. The head is built per pass and reports its own.
    fn build(&self, skip: &BTreeSet<Injected>) -> Built {
        let &Self {
            account,
            admitted,
            cut_credit_token,
            relay,
            selection,
            usage_based,
            uuid_edit,
        } = self;
        let memory_key = admitted.memory_key.as_ref();
        let canonical_model = &admitted.identity.canonical_model;
        // Session memory tracks a repeat of the same wire spelling, not the resolved identity: a resolution
        // landing between two requests for the same spelling must not make the second look like a fresh one.
        let folded_model = &admitted.identity.folded_model;
        let mut edited = admitted.raw.to_vec();
        let mut body_injected = Vec::new();
        let mut inject_betas: Vec<Injected> = Vec::new();
        let writes_cost_money = pays_for_writes(account.kind, usage_based, selection.in_overage);
        // Priced per attempt: a migrated attempt reads its destination's overage, and a same-account
        // retry reuses this body rather than pricing again.
        // A probe replays another turn's markers under that turn's agent, so the branch follows the agent for
        // a probe as for the turn, and a subagent's rewrite never reads the main turn's per-model override.
        let branch = if admitted.identity.agent_id == MAIN_AGENT {
            TtlBranch::Main
        } else {
            TtlBranch::Subagent
        };
        // A client that sends no marker asked for no cache, and the policy adds one only where the
        // operator said so; a count is not the request whose cache it measures, so its markers travel as
        // the client wrote them.
        let priced = match admitted.trace.kind {
            Kind::CountTokens => None,
            Kind::Inference | Kind::Probe => {
                admitted
                    .cache_ttl_policy
                    .ttl_for(canonical_model, branch, writes_cost_money)
            }
        };
        // The one-hour body and its beta stand or fall together: a host that refused the beta cannot
        // serve the hour, so a leg that stripped it, or an account latched against it, dispatches five
        // minutes and reports that.
        let mut ttl = priced.map(|t| {
            if skip.contains(&Injected::ExtendedTtlBeta) {
                CacheTtl::FiveMinutes
            } else {
                t
            }
        });
        // A marker-less body that went as sent claims no TTL, whether because it is a count, because the
        // toggle left it alone or because its class is auxiliary: no beta for it, none dropped for it, and
        // none reported. A body that already carried a marker claims the rewrite's TTL even where the marker
        // already read that way, so a leg does not lose its report to a rewrite that had nothing left to
        // change. A beta naming an hour the body does not carry would be the relay's to answer for on a 400.
        let claims_its_ttl = |edits: &BodyEdits| edits.cache_ttl_marked || edits.cache_ttl_edited;
        // Isolated per account, so a failover never carries one account's previous request id, or the
        // previous message id a diagnostics member names, into another account's memory.
        let previous = memory_key
            .map(|key| relay.memory.previous(key, &account.id, folded_model))
            .unwrap_or_default();
        // The answer the request continues, on the selected account alone: the deepest boundary of its own
        // conversation that holds an answer, else, while a fork has no answer of its own, of the conversation
        // it forked from. A fork that regenerated its parent's tail holds its answer in the memory alone, as
        // the shared boundary keeps the parent's. The session memory's last id is the fallback, as a first
        // turn after a compaction or a model switch has no boundary to match.
        let own_root = admitted
            .identity
            .session_id
            .as_deref()
            .expect("the contract admits no request without a session id");
        let predecessor_under = |root: &str| {
            relay.router.predecessor(&PredecessorQuery {
                canonical_model: &admitted.identity.canonical_model,
                account_id: &account.id,
                key_id: &admitted.key.id,
                key_generation: admitted.key.created_at,
                roots: &[root],
                message_boundaries: &admitted.chains.message_boundaries[..],
            })
        };
        // The first request a session sends to an account other than the one its previous request landed on
        // names a message only the account it left can find. A probe replays its recipe's member, which from a
        // chain's second probe on names a message older than the upstream keeps, and the keepalive reads the
        // cache tokens rather than the reason, so no probe names one. Read from the selection, so the relay keeps
        // no memory of the session's last account, and whatever the pool's switch reads, since the client's
        // member is the one that misses.
        let detach = selection.left.is_some() || admitted.trace.kind == Kind::Probe;
        let named: Option<Option<String>> = (admitted.diagnostics
            && !skip.contains(&Injected::Diagnostics)
            && !admitted.client_diagnostics)
            .then(|| {
                if detach {
                    return None;
                }
                predecessor_under(own_root)
                    .or_else(|| {
                        admitted
                            .identity
                            .forked_from
                            .as_deref()
                            .filter(|_| previous.message_id.is_none())
                            .and_then(predecessor_under)
                    })
                    .or_else(|| previous.message_id.clone())
            });
        let diagnostics = named.as_ref().map(|id| id.as_deref());
        let restore = restore_with(&admitted.restore, &previous, skip);
        // The id the edit reads, never a second read of the session memory, since an answer of the same session
        // and agent on this account can land between the two reads.
        let prev_req = restore
            .as_ref()
            .and_then(|restore| restore.prev_req)
            .map(str::to_string);
        let edits = edit_body(
            &mut edited,
            &NativeEdit {
                account_uuid: uuid_edit,
                upstream_model: &selection.upstream_model,
                restore,
                diagnostics,
                cache_ttl: ttl,
                markerless: admitted.markerless,
                cut_credit_token,
                client_hash: admitted.client_hash,
                sign_placeholder: relay.sign_cch_placeholder,
                detach_diagnostics: detach,
            },
        )?;
        if edits.diagnostics_detached {
            tracing::debug!(
                target: LOG_TARGET,
                account = %account.id,
                re_signed = edits.cch_restamped,
                blanked = matches!(uuid_edit, AccountUuidEdit::Blank),
                "set the client's previous message id to null"
            );
        }
        if !claims_its_ttl(&edits) {
            ttl = None;
        }
        // The edit leaves the value out of a line that holds the client's own field and off an account that
        // refused the field.
        let prev_req = prev_req.filter(|_| edits.restored.contains(&Injected::PrevReq));
        body_injected.extend(edits.restored);
        // Each recorded first-party head with the token is an OAuth one, so an API-key leg leaves without it.
        if account.kind == AccountKind::Oauth
            && !skip.contains(&Injected::ToolProvenanceBeta)
            && admitted
                .restore
                .as_ref()
                .is_some_and(|restore| restore.tool_provenance_beta)
        {
            inject_betas.push(Injected::ToolProvenanceBeta);
        }
        if admitted.diagnostics && !skip.contains(&Injected::CacheDiagnosisBeta) {
            inject_betas.push(Injected::CacheDiagnosisBeta);
        }
        if admitted.thinking_diagnostics && !skip.contains(&Injected::ThinkingBindingBeta) {
            inject_betas.push(Injected::ThinkingBindingBeta);
        }
        if ttl == Some(CacheTtl::OneHour) {
            inject_betas.push(Injected::ExtendedTtlBeta);
        }
        Ok(LegBody {
            body: Bytes::from(edited),
            restored: body_injected,
            betas: inject_betas,
            ttl,
            prev_req,
        })
    }
}

/// The edit of the body's account uuid for this leg, where `account_uuid` is the one the account's credential names.
fn uuid_edit<'a>(
    kind: Kind,
    account: &AccountRow,
    account_uuid: Option<&'a str>,
) -> AccountUuidEdit<'a> {
    match kind {
        // The public `count_tokens` schema carries no `metadata` member and the upstream refuses unknown
        // top-level ones, so there is no slot the account identity could go in. It is not billed either, so
        // nothing is lost by leaving the body without it.
        Kind::CountTokens => AccountUuidEdit::Keep,
        // An API-key leg carries the empty uuid the native client writes on an API key. An OAuth leg carries
        // the account's own, and one whose credential names none leaves the member as sent.
        Kind::Inference | Kind::Probe if account.kind == AccountKind::ApiKey => {
            AccountUuidEdit::Blank
        }
        Kind::Inference | Kind::Probe => {
            account_uuid.map_or(AccountUuidEdit::Keep, AccountUuidEdit::Splice)
        }
    }
}

/// One pass's outbound head and what the pass reports about it and its body.
struct PassHead {
    /// The source of the `diagnostics` member on the pass's body.
    diagnostics: Option<DiagnosticsSource>,
    /// Whether that member names a previous message.
    diagnostics_named: bool,
    headers: Vec<(String, String)>,
    /// The additions of the body and of the head.
    injected: Vec<Injected>,
    /// The source of the thinking-binding beta on the pass's head.
    thinking_diagnostics: Option<DiagnosticsSource>,
}

/// The head of one pass over `built`. `content_length` is the length of the body as it goes on the wire, compressed
/// where `gzip_out` is set.
fn pass_head(
    admitted: &Admitted<'_>,
    credential: &CredentialKind,
    built: &LegBody,
    skip: &BTreeSet<Injected>,
    gzip_out: bool,
    content_length: usize,
) -> PassHead {
    // `built.betas` is what this leg asks for; what the caller already sent is the head builder's to
    // find, and only the builder's own report joins `built.restored` in what a 400 may be matched against.
    // A five-minute body carries no extended beta, whichever leg wrote it: the caller's own
    // (`CLAUDE_CODE_PROMPT_CACHE_TTL=1h`) or one an earlier attempt injected.
    let drop_betas: &[&str] = if built.ttl == Some(CacheTtl::FiveMinutes) {
        &[EXTENDED_TTL_BETA]
    } else {
        &[]
    };
    // A latched or freshly stripped `ClientRequestId` means this leg generates none: the id is the
    // relay's own addition, and the account has already refused it once.
    let client_request_id = admitted
        .restore
        .as_ref()
        .filter(|_| !skip.contains(&Injected::ClientRequestId))
        .map(|_| uuid_v4());
    // The header goes to both account kinds, as the request id does, and a latched or freshly stripped one
    // stays off this leg as the id does.
    let restore_request_class = admitted
        .restore
        .as_ref()
        .is_some_and(|restore| restore.request_class_header)
        && !skip.contains(&Injected::FirstPartyRequestClass);
    let head = outbound_headers(
        admitted.caller,
        admitted.original,
        credential,
        dispatch::UPSTREAM_AUTHORITY,
        content_length,
        gzip_out.then_some("gzip"),
        client_request_id.as_deref(),
        restore_request_class,
        &built.betas,
        drop_betas,
    );
    let injected: Vec<Injected> = built
        .restored
        .iter()
        .chain(&head.injected)
        .copied()
        .collect();
    // The source of the member on this pass's body: a strip retry rebuilt the body without it, so its pass
    // reads none and remembers nothing.
    let diagnostics = source_of(
        admitted.client_diagnostics,
        built.restored.contains(&Injected::Diagnostics),
    );
    // Read off the body this pass sends, so the client's own member and the router's insertion are judged
    // alike.
    let diagnostics_named = diagnostics.is_some()
        && phoebis_cch::string_member_span(&built.body, &["diagnostics", "previous_message_id"])
            .is_some();
    // The builder keeps each token the caller sent apart from the betas it drops and the OAuth claim, so a
    // token it did not add is the caller's.
    // The head builder appends the beta only where the caller's list lacks it, so the two sources never meet,
    // and a pass rebuilt after a strip of the beta asks for it no more and reads none.
    let thinking_diagnostics = source_of(
        lists(&head.headers, "anthropic-beta", |token| {
            token == Injected::ThinkingBindingBeta.wire_name()
        }),
        head.injected.contains(&Injected::ThinkingBindingBeta),
    );
    PassHead {
        diagnostics,
        diagnostics_named,
        headers: head.headers,
        injected,
        thinking_diagnostics,
    }
}

impl Relay {
    /// The refusal of a request whose key moved to another pool between its admission and its selection.
    async fn pool_moved(
        &self,
        admitted: &Admitted<'_>,
        selection: &Selection,
        attempt: u8,
        end_guard: &mut Option<EndGuard>,
    ) -> Option<Response> {
        // The admission pinned this pool's policy and the row's attribution; a selection on a newer revision
        // resolved the key's current pool, so a key moved between the two would dispatch under one pool's policy
        // on another's member. Refused with the router's own 503 and a one-second retry: the next request admits
        // under the new pool.
        if admitted.pool_id.as_deref() != Some(selection.pool_id.as_str()) {
            tracing::warn!(
                target: LOG_TARGET,
                key = %admitted.key.id,
                admitted_pool = ?admitted.pool_id,
                selected_pool = %selection.pool_id,
                obstacle = "pool_moved",
                "the key moved between pools after admission, so the request is refused"
            );
            let mut outcome = admitted.outcome("", 0, attempt, false, None, None);
            outcome.obstacle = Some(ProbeObstacle::PoolMoved);
            ending(end_guard, REFUSED);
            return Some(
                self.answer_failure(admitted.trace, pool_moved_failure(), outcome)
                    .await,
            );
        }
        None
    }

    /// Whether the leg cuts the body's fallback credit token.
    fn cuts_credit_token(
        &self,
        admitted: &Admitted<'_>,
        account: &AccountRow,
        credit: Option<&CreditAccount>,
    ) -> bool {
        // A credit token is good on the organization that issued it alone. It stays on a request to the account that
        // issued it, under the incarnation that issued it, whatever the router holds for that account. On each other
        // request it stays only where both organizations are known and equal. Where an issuer was replaced under its
        // id, the id names another account now. A served account that the registry replaced since its credential was
        // read names no organization. The four reads take one snapshot, so a reload between them cannot pair two
        // registries.
        admitted.credit_token_member && {
            let snapshot = self.router.snapshot();
            let issuer = credit.filter(|issuer| {
                snapshot
                    .holder(&issuer.account_id, issuer.incarnation)
                    .is_some()
            });
            let served = snapshot
                .holder(&account.id, account.incarnation)
                .and_then(|_| snapshot.organization(&account.id));
            let own = issuer.is_some_and(|issuer| {
                issuer.account_id == account.id && issuer.incarnation == account.incarnation
            });
            let same_organization = issuer
                .and_then(|issuer| snapshot.organization(&issuer.account_id))
                .zip(served)
                .is_some_and(|(issuer, served)| issuer == served);
            !(own || same_organization)
        }
    }

    /// One account's leg of the request. `attempt` is the wire-submission index every bus event and attempt row
    /// carries. `seq` is the selecting decision's, which every pass of the leg reports its cache map under.
    /// `end_guard` is the request's own end report, which a committed stream takes into its body and every pass of
    /// the leg re-arms with its attempt. `selected` is the ticket the selection charged for the leg's first pass.
    /// `usage_based` is the account's class, read once by the selection loop, so a reload during the leg never files
    /// its selection and its outcome under two classes. `credit` is the issuer of the body's fallback credit token
    /// that the selection read, `None` for a body without a token or a token the relay does not remember.
    ///
    /// An OAuth 401 runs the refresh ladder on this account: a refresh, and after one that failed without a conclusive
    /// answer a second once the account's backoff clears, the ticket held through the wait. The token endpoint's floor
    /// is waited out once per request, through `Admitted::floor_held`, since a second account's bad minute is the same
    /// minute. Every wait ends at `Admitted::deadline`, past which the attempt loop answers the exhaustion.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn dispatch_to(
        &self,
        admitted: &Admitted<'_>,
        selection: &Selection,
        credit: Option<&CreditAccount>,
        seq: u32,
        cancel: &CancellationToken,
        mut selected: Option<AccountTicket>,
        funding_ordinal: Option<u64>,
        usage_based: bool,
        attempt: &mut u8,
        end_guard: &mut Option<EndGuard>,
    ) -> Leg {
        if let Some(response) = self
            .pool_moved(admitted, selection, *attempt, end_guard)
            .await
        {
            return Leg::Respond(response);
        }
        // The row the router selected, not one looked up again in the admission snapshot: the endpoint a
        // request goes out to and the credential it carries have to be the pair one snapshot held.
        let account = &selection.account;
        let pin_epoch = selection.pin.as_ref().map(|pin| pin.epoch);
        // No wire submission, so the index does not move: the account is already in `attempted`, and the next
        // selection skips it. The outer loop is bounded by the pool size, because each account is selected
        // at most once per request.
        let mut credential = match self.credential(account).await {
            Ok(credential) => credential,
            Err(NoCredential::Marked) => return Leg::FailOver { auth_marked: true },
            Err(NoCredential::Stale | NoCredential::Unavailable) => {
                return Leg::FailOver { auth_marked: false }
            }
        };
        // Stable across a same-account replay: an OAuth refresh replaces the token, never the account identity
        // it names, so this is read once rather than in `LegBuild::build`.
        let account_uuid = match admitted.trace.kind {
            Kind::CountTokens => None,
            Kind::Inference | Kind::Probe => credential.account_uuid.clone(),
        };
        let uuid_edit = uuid_edit(admitted.trace.kind, account, account_uuid.as_deref());
        let memory_key = admitted.memory_key.as_ref();
        // A failover leg may follow a long first one; the key may have been evicted and saved meanwhile, and
        // `build` reads the map alone.
        if let Some(key) = memory_key {
            self.memory.restore(key, (self.clock)()).await;
        }
        let cut_credit_token = self.cuts_credit_token(admitted, account, credit);
        let leg_build = LegBuild {
            account,
            admitted,
            cut_credit_token,
            relay: self,
            selection,
            usage_based,
            uuid_edit,
        };
        // Seeded from what this account has already refused, so a leg the operator has not touched since the
        // last 400 never resubmits a field or a beta the upstream is known to reject.
        let mut skip: BTreeSet<Injected> = self.memory.refused(account);
        let mut built = match leg_build.build(&skip) {
            Ok(built) => built,
            Err(error) => {
                ending(end_guard, REFUSED);
                return Leg::Respond(
                    self.refused_admitted(admitted, *attempt, relay_failure(&error))
                        .await,
                );
            }
        };
        let gzip_out = match self.limits.upstream_gzip {
            UpstreamGzip::On => true,
            UpstreamGzip::Off => false,
            UpstreamGzip::Auto => admitted.client_gzip,
        };
        // Encoded once per build: every pass of the leg sends the same bytes, so a retry or a replay reuses them
        // rather than copying or compressing the body again.
        let on_the_wire = |edited: &Bytes| {
            if gzip_out {
                Bytes::from(phoebis_transport::encode::gzip(edited))
            } else {
                edited.clone()
            }
        };
        let mut wire_body = on_the_wire(&built.body);
        let authority = dispatch::UPSTREAM_AUTHORITY;
        let pool_key = PoolKey {
            account_id: account.id.clone(),
            host: authority.to_string(),
        };
        let mut fresh = false;
        let mut retried = false;
        let mut retried_in_place = false;
        let mut replayed = false;
        let mut stripped: Vec<Injected> = Vec::new();
        // Built before the pass loop, so every pass of the leg shares it and a pass that continues drops nothing, with
        // the attempt the selection wrote the landing's mark under. A count carries no mark.
        let mut leg_head = (admitted.trace.kind != Kind::CountTokens).then(|| HeadGuard {
            bodies: self.bodies.clone(),
            clock: self.clock.clone(),
            heads: self.heads.clone(),
            router: self.router.clone(),
            request_id: admitted.trace.request_id.clone(),
            attempt: u32::from(*attempt) + 1,
            sent: false,
            goes_on: false,
        });

        loop {
            // The wire-submission index is a u8 on the bus and the attempt row, so 255 submissions per request
            // is the technical bound; the pool's size is the practical one, and no pool approaches it.
            if *attempt == u8::MAX {
                return Leg::AtCap;
            }
            *attempt += 1;
            if let Some(guard) = end_guard.as_mut() {
                guard.rearm(*attempt);
            }
            // One per wire attempt. The first pass's was charged by its selection, so the count the selector read
            // is the one it charged; a later pass takes its own before the dial. A pass that ends without
            // committing a stream drops it with its response half, before the next pass or leg takes one. A
            // token count takes none on any pass: it is bound to no cap.
            let count = admitted.trace.kind == Kind::CountTokens;
            let ticket = selected.take().or_else(|| {
                (!count).then(|| {
                    self.router
                        .in_flight()
                        .dispatched(&account.id, (self.clock)())
                })
            });
            admitted
                .trace
                .selected(
                    *attempt,
                    selection,
                    usage_based,
                    (self.clock)(),
                    cache_ttl_ms(built.ttl),
                    built.prev_req.clone(),
                )
                .await;
            let head = pass_head(
                admitted,
                &credential.kind,
                &built,
                &skip,
                gzip_out,
                wire_body.len(),
            );
            let responding = Responding {
                account,
                admitted,
                attempt: *attempt,
                body: &built.body,
                auth_marked: false,
                cache_ttl_ms: cache_ttl_ms(built.ttl),
                can_retry_in_place: !retried_in_place,
                cancel,
                credential_generation: credential.generation,
                diagnostics: head.diagnostics,
                diagnostics_named: head.diagnostics_named,
                end_guard: &mut *end_guard,
                fresh_pin: selection.pin.is_some() && !selection.trace.renewed,
                funding_ordinal,
                head: &mut leg_head,
                injected: &head.injected,
                pin_epoch,
                replayed,
                selection,
                seq,
                stripped: &stripped,
                thinking_diagnostics: head.thinking_diagnostics,
                ticket,
            };
            let request = RawRequest {
                method: "POST",
                target: admitted.target.to_string(),
                headers: head.headers,
                body: wire_body.clone(),
            };
            let dispatched = match dispatch::attempt(self, &request, &pool_key, fresh, cancel).await
            {
                Err(failure) => Err(failure),
                Ok(sent) => Ok(self
                    .respond(
                        responding,
                        sent,
                        Checkin {
                            pool: self.pool.clone(),
                            key: pool_key.clone(),
                        },
                    )
                    .await),
            };
            let dispatched = match dispatched {
                Err(AttemptFailure::Unsent { detail, connect }) if !retried => {
                    tracing::debug!(
                        target: LOG_TARGET,
                        account = %account.id,
                        %detail,
                        connect,
                        "retrying a request that never reached the upstream"
                    );
                    // A cancellation that ends the wait answers as one during the attempt, since nothing was written.
                    if connect
                        && until_canceled(tokio::time::sleep(dispatch::CONNECT_RETRY_WAIT), cancel)
                            .await
                            .is_none()
                    {
                        Err(AttemptFailure::Canceled)
                    } else {
                        fresh = true;
                        retried = true;
                        continue;
                    }
                }
                dispatched => dispatched,
            };
            let next = match dispatched {
                Ok(next) => next,
                Err(AttemptFailure::Canceled) => {
                    let outcome = admitted.outcome(
                        &account.id,
                        0,
                        *attempt,
                        false,
                        pin_epoch,
                        cache_ttl_ms(built.ttl),
                    );
                    return Leg::Respond(
                        self.answer_failure(admitted.trace, ACCOUNT_CANCELED, outcome)
                            .await,
                    );
                }
                Err(AttemptFailure::Unresolved) => {
                    tracing::warn!(
                        target: LOG_TARGET,
                        host = %authority,
                        "the upstream host does not resolve"
                    );
                    Next::FailOver { auth_marked: false }
                }
                Err(failure) => {
                    let written = matches!(failure, AttemptFailure::Lost(_));
                    tracing::warn!(
                        target: LOG_TARGET,
                        account = %account.id,
                        %failure,
                        "the upstream did not answer"
                    );
                    ending(end_guard, TRANSPORT_ERROR);
                    let outcome = admitted.outcome(
                        &account.id,
                        0,
                        *attempt,
                        written,
                        pin_epoch,
                        cache_ttl_ms(built.ttl),
                    );
                    return Leg::Respond(
                        self.answer_failure(admitted.trace, UPSTREAM_UNREACHABLE, outcome)
                            .await,
                    );
                }
            };
            match next {
                Next::Replay(refreshed) => {
                    credential = refreshed;
                    replayed = true;
                    fresh = false;
                }
                Next::FailOver { auth_marked } => {
                    // The next leg's landing writes a mark of its own, which that leg's answer clears.
                    if let Some(leg_head) = leg_head.as_mut() {
                        leg_head.goes_on();
                    }
                    return Leg::FailOver { auth_marked };
                }
                // The leg answers the client with this pass, so no later head comes on it. A pass the leg retries in
                // place, replays or strips signals nothing, since the next pass answers for the leg.
                Next::Respond(response) => {
                    if let Some(leg_head) = leg_head.as_mut() {
                        leg_head.arrived((self.clock)());
                    }
                    return Leg::Respond(response);
                }
                // The same account and the same credential once the throttle has passed.
                Next::RetryInPlace(delay) => {
                    if until_canceled(tokio::time::sleep(delay), cancel)
                        .await
                        .is_none()
                    {
                        let outcome = admitted.outcome(
                            &account.id,
                            0,
                            *attempt,
                            true,
                            pin_epoch,
                            cache_ttl_ms(built.ttl),
                        );
                        return Leg::Respond(
                            self.answer_failure(admitted.trace, ACCOUNT_CANCELED, outcome)
                                .await,
                        );
                    }
                    retried_in_place = true;
                    fresh = false;
                }
                Next::Strip(items) => {
                    skip.extend(items.iter().copied());
                    // `skip` only grew from a set `build` already succeeded with, so the rebuild fails only if
                    // the body stopped being editable between two edits of the same bytes.
                    match leg_build.build(&skip) {
                        Ok(rebuilt) => {
                            wire_body = on_the_wire(&rebuilt.body);
                            built = rebuilt;
                        }
                        Err(error) => {
                            tracing::error!(
                                target: LOG_TARGET,
                                account = %account.id,
                                %error,
                                "a strip retry could not rebuild the body it just stripped from"
                            );
                            ending(end_guard, REFUSED);
                            return Leg::Respond(
                                self.refused_admitted(admitted, *attempt, relay_failure(&error))
                                    .await,
                            );
                        }
                    }
                    // The next pass submits the corrected body on this account, and `stripped` keeps the
                    // strip to one round per leg.
                    stripped = items;
                    fresh = false;
                    continue;
                }
            }
        }
    }
}

/// What one selected account produced: an answer for the caller; nothing, in which case the loop selects the
/// next account; or the end of the wire-submission index, which the loop answers as the pool's untimed
/// exhaustion. The account is already in `attempted` in every case.
pub(super) enum Leg {
    AtCap,
    /// `auth_marked` is whether the leg marked its account `reauth_required`.
    FailOver {
        auth_marked: bool,
    },
    Respond(Response),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_usage_based_seat_pays_for_every_cache_write_as_an_api_key_account_does() {
        assert!(
            pays_for_writes(AccountKind::Oauth, true, false),
            "a usage-based seat bills every write in dollars, so the metered set applies"
        );
        assert!(pays_for_writes(AccountKind::ApiKey, false, false));
        assert!(
            pays_for_writes(AccountKind::Oauth, false, true),
            "a plan seat in overage pays for its writes"
        );
        assert!(
            !pays_for_writes(AccountKind::Oauth, false, false),
            "a plan seat on its plan quota keeps the plan set"
        );
    }
}
