//! The Messages routes: admission against the registry, the account the router selects, the failover loop
//! across accounts, and the response the caller gets.

mod attempts;
mod contract;
mod guardrails;
mod key;
mod parse;
mod read;
mod stamp;

mod answer;
mod credential;
mod forward;
mod guards;
mod reports;
mod respond;
mod trace;

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::map_response;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, head, post};
use axum::{Json, Router};
use bytes::Bytes;
use phoebis_bus::{AutoMode, Bus, DiagnosticsSource, GuardrailMatch, Kind, Outcome};
use phoebis_cch::Stamp;
use phoebis_guardrails::{evaluate_all, Evaluation, RequestFacts};
use phoebis_oauth::{Clock, CredentialManager};
use phoebis_routing::{
    resolve, AccountTicket, ChainFacts, CohortHold, ConversationLookup, CreditAccount, Exhaustion,
    HoldFacts, HoldReason, Holder, JudgedCharge, LaneFacts, PinnedObstacle, Portability,
    PredecessorQuery, Presented, Refusal, RefusalFacts, RefusedRequest, RequestFlags, ResolveError,
    RouterHandle, SelectRequest, SelectResult, Selection, MAIN_AGENT,
};
use phoebis_store::{AccountKind, ApiKeyRow, MemoryStore, Store};
use phoebis_transport::decode::{decoder, Decoder, Encoding};
use phoebis_transport::pool::{Pool, PoolKey};
use phoebis_transport::request::RawRequest;
use phoebis_transport::response::lists;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::billing::Restore;
use crate::body::{AccountUuidEdit, RepeatedMember, UserIdForm, VersionCheck, EXTENDED_TTL_BETA};
use crate::budget::{BodyBudget, BodyReads};
use crate::casing::OriginalHead;
use crate::catalog::CatalogService;
use crate::chains::Chains;
use crate::credit::CreditStore;
use crate::dispatch::{self, until_canceled, AttemptFailure};
use crate::errors::{
    body_budget_exhausted, body_over_budget, no_store_answer, relay_failure, ACCOUNT_CANCELED,
    CLIENT_GONE_CODE, GUARDRAIL_BLOCKED, KEY_REFUSED, METHOD_NOT_ALLOWED, MODEL_NOT_ALLOWED,
    NOT_FOUND, ROUTER_SHUTDOWN_CODE, ROUTER_UNAVAILABLE, UPSTREAM_UNREACHABLE,
};
use crate::exhaustion::pool_moved_failure;
use crate::facts::{
    element_count, reserved_first_key, AttributionLine, BodyFacts, ClientHints, MAX_BODY_ELEMENTS,
    TREE_BYTES_PER_ELEMENT,
};
use crate::headers::outbound_headers;
use crate::identity::{
    climb, contract_gap, identify, restores_prev_req, single_value_fault, PendingReports,
    RequestIdentity, PENDING_REPORT_WAIT,
};
use crate::memory::{
    uuid_v4, Injected, MemoryKey, Previous, SessionMemory, MEMORY_CAP, MEMORY_IDLE_MS,
};
use crate::observe::wants_stream;
use crate::stream::{Checkin, TurnClass};
use crate::{
    edit_body, BodyEdits, BodyMember, CacheTtl, CacheTtlPolicy, DriftKind, Markerless, NativeEdit,
    RelayError, TtlBranch, UpstreamGzip,
};

use answer::LocalRefusal;
use attempts::{body_tokens, Waited, ATTEMPT_DEADLINE_MARGIN};
use contract::ContractBreach;
pub(crate) use credential::report_landed;
use credential::{NoCredential, SecretEntry};
pub(crate) use forward::{built, copied_head, upstream_code, with_line};
use guardrails::HeaderMapLookup;
use guards::{ending, head_of, EndGuard, HeadEntry, HeadGuard, Heads, EXHAUSTED};
pub(crate) use guards::{Guards, CANCELED, REFUSED, TRANSPORT_ERROR};
use parse::repeated_member;
pub(crate) use read::read_outcome;
use respond::{Next, Responding};
use stamp::{
    from_build, PrevReqSource, RestoreContext, FIRST_PARTY_REQUEST_CLASS_FROM, TOOL_PROVENANCE_FROM,
};
use trace::{client_facts, Observed};
pub(crate) use trace::{publish_as, publish_from_drop, Trace};

/// An operator's log filter or alert selects the relay's lines by this name, which is not the path of the child
/// module that writes them.
const LOG_TARGET: &str = "phoebis_relay::messages";

/// How often the session memory's changes reach the store; a crash loses at most this much of it, and the
/// shutdown flushes the rest.
pub const MEMORY_FLUSH_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// The bytes of request bodies the process holds at once, across every connection.
    pub body_budget_bytes: u64,
    /// The longest a request's bodies may be kept, whatever a key or pool was left holding: an operator who
    /// lowers the global maximum means it from the next request, not from the next write of every stored row.
    pub body_capture_max_hours: u32,
    /// How long a request body may take to arrive after authentication.
    pub body_read_timeout: Duration,
    /// The bound on a connection's checkout, the connect and the TLS handshake; its timeout is `Unsent`.
    pub connect_timeout: Duration,
    /// How long an account is cooled when the upstream rejected it without saying for how long.
    pub cooldown_fallback: Duration,
    /// The whole of a domain check: its wait for a place, its send and its answer.
    pub domain_check_timeout: Duration,
    /// The domain checks one source address has in flight at one time.
    pub domain_checks_per_source: usize,
    /// The domain checks in flight at one time, whatever their source.
    pub domain_checks_total: usize,
    pub head_timeout: Duration,
    pub hold_timeout: Duration,
    /// The longest an upstream may go silent mid-stream before the relay gives up, and the longest the client may
    /// leave one piece of its answer untaken before it counts as gone.
    pub idle_timeout: Duration,
    /// The bodies one key may have arriving at once.
    pub key_body_reads: u32,
    /// The open sockets of one key on the feature listener.
    pub key_sockets: usize,
    pub max_request_bytes: usize,
    /// How long an account is skipped for a model it answered 404 for.
    pub model_rejection: Duration,
    /// How often an open socket of the feature listener is checked against the registry.
    pub socket_check_interval: Duration,
    /// How long an open socket of the feature listener may move no byte in either direction, and on Linux the kernel's
    /// bound on how long the bytes sent to the socket's client may stay unacknowledged, or wait unsent behind a client
    /// that takes none.
    pub socket_idle_timeout: Duration,
    /// The open sockets of the feature listener, whatever their key.
    pub sockets_total: usize,
    pub upstream_gzip: UpstreamGzip,
}

/// What one relayed request cost and how it ended, attached to the response for the accounting layer that
/// wraps the relay.
#[derive(Clone, Debug)]
pub struct RelayOutcome {
    pub request_id: String,
    pub key_id: Option<String>,
    pub pool_id: Option<String>,
    pub session_id: Option<String>,
    pub canonical_model: Option<String>,
    pub account_id: String,
    pub upstream_status: u16,
    /// How many times this request was submitted to an upstream, zero for one refused before it got that far.
    pub attempt: u8,
    /// Whether the request was written to the upstream in full, which is what decides if it may have been
    /// billed even when no response came back.
    pub written: bool,
    /// `Hash` when the caller stamped a billing hash this build cannot reproduce, `VersionSuffix` when its
    /// `cc_version` suffix does not reproduce from the prompt and the user agent; in either case nothing was
    /// sent upstream.
    pub client_drift: Option<DriftKind>,
    /// The item or the header fault a `client_contract` refusal named, `None` for every other request.
    pub client_contract: Option<&'static str>,
    pub client_version: Option<String>,
    pub error_code: Option<String>,
    /// The outcome a local answer files under, set beside `error_code` by the answer that names the code. `None` for
    /// an answer the upstream's status decides.
    pub class: Option<Outcome>,
    pub pin_epoch: Option<u64>,
    pub received_at: i64,
    /// When the head that answered the caller arrived, which a local answer never has.
    pub head_at: Option<i64>,
    /// The upstream's own `request-id` response header on the committed attempt, `None` for a local answer or an
    /// upstream that sent none.
    pub upstream_request_id: Option<String>,
    /// The TTL the relay rewrote the body to on this attempt, in milliseconds; `None` when the body went as sent.
    pub cache_ttl_ms: Option<i64>,
    /// The head's unified `overage-in-use` flag on the committed attempt, the fact the ledger files the request's
    /// funding under; `None` for a local answer or a head without the unified headers.
    pub overage_in_use: Option<bool>,
    /// The served account's kind as the leg that answered stamped it at its selection, whether the upstream's head or
    /// the relay's own answer followed. It rides the outcome so a probe's credit files beside its request row off the
    /// answer alone, an account that leaves the registry while the probe is in flight included. `None` for an answer
    /// the relay built before any selection.
    pub account_kind: Option<AccountKind>,
    /// The served account's class as the leg stamped it beside `account_kind`, so a probe settles under the funding
    /// its request row takes. False for an answer the relay built before any selection.
    pub usage_based: bool,
    /// The source of the `diagnostics` member on the answering leg's body; `None` for an answer the relay built
    /// before any leg and for a leg that sent none.
    pub diagnostics: Option<DiagnosticsSource>,
    /// Whether that member's `previous_message_id` named a message. A null `diagnostics` member in the answer reads
    /// `none` only then, since a member that named no message gave the upstream nothing to compare.
    pub diagnostics_named: bool,
    /// The source of the thinking-binding beta on the answering leg's head, `None` for an answer the relay built
    /// before any leg and for a leg whose head went without it.
    pub thinking_diagnostics: Option<DiagnosticsSource>,
    /// The obstacle the keepalive holds a probe's agent on rather than pausing it as an exhausted pool, `None`
    /// otherwise.
    pub obstacle: Option<ProbeObstacle>,
    /// The holds this request waited through, the summary `phoebis_routing::cohort_hold` gives; `None` for none.
    pub held: Option<CohortHold>,
    /// The router's answer on a classifier call's charge for the leg that answered (`Judged::charge`), which the
    /// completion names `client_off` where it reads `Off`. `None` for every other request and for an answer the
    /// relay built before any leg.
    pub judged: Option<JudgedCharge>,
}

impl RelayOutcome {
    /// Writes `error_code` and `class` together, so no local answer files a code under the upstream's status.
    fn answered(&mut self, code: &str, class: Outcome) {
        self.error_code = Some(code.to_string());
        self.class = Some(class);
    }
}

/// The obstacle `RelayOutcome` names for a probe the keepalive holds on rather than pausing as an exhausted pool.
/// The selector's pinned standings (`PinnedObstacle`) keep their words: `attempted`, `budget_unknown`, `no_pin`,
/// `operator`, `pin_moved` and `subscription_ended`, each answered untimed since no wait clears it, and `cooldown`,
/// `credits`, `overage` and `spent`, each answered as a wait. The relay adds three of its own: `budget` for a probe the
/// selector answered with the pinned member's spend budget window, `pool_moved` for a request whose key moved to
/// another pool between its admission and its selection, which the keepalive retries since the next probe admits under
/// the new pool, and `reauth_required` for a probe whose leg marked its account for re-authentication, which the
/// keepalive pauses under its authentication reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeObstacle {
    Attempted,
    Budget,
    BudgetUnknown,
    Cooldown,
    Credits,
    NoPin,
    Operator,
    Overage,
    PinMoved,
    PoolMoved,
    ReauthRequired,
    Spent,
    SubscriptionEnded,
}

impl From<PinnedObstacle> for ProbeObstacle {
    fn from(obstacle: PinnedObstacle) -> ProbeObstacle {
        match obstacle {
            PinnedObstacle::Attempted => ProbeObstacle::Attempted,
            PinnedObstacle::BudgetUnknown => ProbeObstacle::BudgetUnknown,
            PinnedObstacle::Cooldown { .. } => ProbeObstacle::Cooldown,
            PinnedObstacle::Credits => ProbeObstacle::Credits,
            PinnedObstacle::NoPin => ProbeObstacle::NoPin,
            PinnedObstacle::Operator => ProbeObstacle::Operator,
            PinnedObstacle::Overage { .. } => ProbeObstacle::Overage,
            PinnedObstacle::PinMoved => ProbeObstacle::PinMoved,
            PinnedObstacle::Spent { .. } => ProbeObstacle::Spent,
            PinnedObstacle::SubscriptionEnded => ProbeObstacle::SubscriptionEnded,
        }
    }
}

/// Marks a request the keepalive engine sent on a session's behalf, and names the key it runs under and the
/// `cc_prev_req` value that its turn wrote. The engine never holds a key's secret (the store keeps a digest), so a
/// probe authenticates by id; the extension can only be set in process, so the by-id path is not reachable from the
/// socket.
#[derive(Clone, Debug)]
pub struct Probe {
    pub key_id: String,
    /// The generation of the key the recipe was retained under; the relay refuses a probe whose key now carries
    /// another one, so no probe crosses into a replacement key's pool.
    pub key_generation: i64,
    /// The holder the recipe was last answered on, which the selection compares with the session's live pin.
    pub holder: Holder,
    /// The `cc_prev_req` value that the leg of the probe's turn wrote on the holder, `None` where it wrote none.
    pub prev_req: Option<String>,
}

pub struct Relay {
    accounting: Option<AccountingSource>,
    /// Every body task `relay_body` spawns runs under this, so a shutdown can wait for the completion a body
    /// task publishes after its connection was cut. A feature call's end publishes under it too.
    pub(crate) bodies: TaskTracker,
    body_budget: Arc<BodyBudget>,
    pub(crate) body_reads: BodyReads,
    pub(crate) bus: Option<Bus>,
    catalog: Arc<CatalogService>,
    pub(crate) clock: Clock,
    /// The issuer of each fallback credit token a refusal carried, by the token's digest, which places the next body
    /// carrying the token on the account whose organization takes it.
    credits: Arc<CreditStore>,
    /// The decoders built for the hold's reads of a response.
    #[cfg(feature = "debug-hooks")]
    pub(crate) decoders_built: Arc<std::sync::atomic::AtomicU64>,
    /// The feature CA's certificate. Without one the download's path is an unknown route, which a launcher reads as a
    /// router without the features.
    feature_ca: Option<Bytes>,
    heads: Arc<Heads>,
    pub(crate) limits: Limits,
    pub(crate) manager: Arc<CredentialManager>,
    memory: Arc<SessionMemory>,
    /// The sequence of the affinity report each conversation's last answer enqueued, which the next turn's
    /// climb waits on.
    pending_reports: Arc<PendingReports>,
    pub(crate) pool: Arc<Pool>,
    /// The pinned profile's name, for the drift warn the operator reads; empty where nothing names one.
    profile_name: String,
    readiness: Option<ReadinessSource>,
    router: RouterHandle,
    /// The API keys legs dispatch with, by account id, so a leg reads no registry while its row's lineage
    /// and the snapshot's generation hold.
    secrets: Mutex<HashMap<String, SecretEntry>>,
    shutdown_mark: Option<ShutdownMark>,
    /// `proxy.sign_cch_placeholder`: whether a restored `cch=00000` is signed rather than sent as the placeholder.
    sign_cch_placeholder: bool,
    store: Arc<Store>,
}

/// The components `/api/ready` names dead, read on every ask. A closure rather than the handles themselves, so
/// the relay needs no dependency on the crate that composes them.
pub type ReadinessSource = Arc<dyn Fn() -> Vec<&'static str> + Send + Sync>;

/// The ledger's standing at admission, read on every inference, count-tokens and probe request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Accounting {
    pub behind: bool,
}

/// What admission reads the ledger's standing through: a closure, as `ReadinessSource` is, so the relay needs no
/// dependency on the ledger crate. The argument is true for the reading that decides a `ledger_behind` answer, which
/// the ledger counts, and false for one taken at a refusal of another kind.
pub type AccountingSource = Arc<dyn Fn(bool) -> Accounting + Send + Sync>;

/// Set by the router before it aborts the proxy listener, and by the listener before it cuts what is still open at its
/// own drain deadline, so an end either cut causes is booked as the router's own cut rather than the caller's leaving.
/// Memory, read on the end's path alone.
pub type ShutdownMark = Arc<AtomicBool>;

/// `router_shutdown` while the mark is set, else `client_gone`.
pub(crate) fn cut_code(mark: Option<&ShutdownMark>) -> &'static str {
    match mark {
        Some(mark) if mark.load(Ordering::SeqCst) => ROUTER_SHUTDOWN_CODE,
        _ => CLIENT_GONE_CODE,
    }
}

impl Relay {
    pub fn new(
        store: Arc<Store>,
        manager: Arc<CredentialManager>,
        pool: Arc<Pool>,
        router: RouterHandle,
        clock: Clock,
        limits: Limits,
        catalog: Arc<CatalogService>,
    ) -> Relay {
        Relay {
            accounting: None,
            bodies: TaskTracker::new(),
            body_budget: BodyBudget::new(limits.body_budget_bytes),
            body_reads: BodyReads::default(),
            bus: None,
            catalog,
            clock,
            credits: Arc::new(CreditStore::new()),
            #[cfg(feature = "debug-hooks")]
            decoders_built: Arc::default(),
            feature_ca: None,
            heads: Arc::new(Mutex::new(HashMap::new())),
            limits,
            manager,
            memory: Arc::new(SessionMemory::new(MEMORY_CAP, MEMORY_IDLE_MS)),
            pending_reports: Arc::new(PendingReports::default()),
            pool,
            profile_name: String::new(),
            readiness: None,
            router,
            secrets: Mutex::new(HashMap::new()),
            shutdown_mark: None,
            sign_cch_placeholder: false,
            store,
        }
    }

    pub fn catalog(&self) -> &Arc<CatalogService> {
        &self.catalog
    }

    pub(crate) fn router(&self) -> &RouterHandle {
        &self.router
    }

    pub(crate) fn shutdown_mark(&self) -> Option<ShutdownMark> {
        self.shutdown_mark.clone()
    }

    /// The live requests the head map holds an entry for, so a test can tell that none outlives its request.
    #[cfg(feature = "debug-hooks")]
    pub fn heads_pending(&self) -> usize {
        self.heads.lock().expect(guards::HEADS_POISONED).len()
    }

    /// A decoder for the relay's own read of a response body, the hold's inspection copy.
    fn copy_decoder(&self, coding: Encoding) -> Box<dyn Decoder> {
        #[cfg(feature = "debug-hooks")]
        self.decoders_built.fetch_add(1, Ordering::Relaxed);
        decoder(coding)
    }

    /// Attaches the bus every relayed request is published to. Without one the relay publishes nothing.
    pub fn with_bus(self, bus: Bus) -> Relay {
        Relay {
            bus: Some(bus),
            ..self
        }
    }

    /// The feature CA's certificate, which `GET /v0/features/ca.pem` then serves without a key.
    pub fn with_feature_ca(self, pem: Bytes) -> Relay {
        Relay {
            feature_ca: Some(pem),
            ..self
        }
    }

    /// Attaches the shutdown mark. Without one every closed channel reads as the caller's leaving.
    pub fn with_shutdown_mark(self, mark: ShutdownMark) -> Relay {
        Relay {
            shutdown_mark: Some(mark),
            ..self
        }
    }

    /// What `/api/ready` reads; without it the route answers ready, which the relay's own tests rely on.
    pub fn with_readiness(self, source: ReadinessSource) -> Relay {
        Relay {
            readiness: Some(source),
            ..self
        }
    }

    /// What admission reads the ledger's standing through; without it every request is admitted, which the
    /// relay's own tests rely on.
    pub fn with_accounting(self, source: AccountingSource) -> Relay {
        Relay {
            accounting: Some(source),
            ..self
        }
    }

    /// `proxy.sign_cch_placeholder`.
    pub fn with_signed_placeholder(self, on: bool) -> Relay {
        Relay {
            sign_cch_placeholder: on,
            ..self
        }
    }

    /// The pinned profile's name, for the drift warn the operator reads.
    pub fn with_profile_name(self, name: &str) -> Relay {
        Relay {
            profile_name: name.to_string(),
            ..self
        }
    }

    /// The session memory's bounds from the bootstrap file: the entries held in process and how long one may
    /// go unseen before it is dropped from memory.
    pub fn with_session_memory(self, cap: usize, idle: Duration) -> Relay {
        Relay {
            memory: Arc::new(SessionMemory::new(cap, idle.as_millis() as i64)),
            ..self
        }
    }

    /// Tier 2 of the session memory and how long its rows are kept past a session's last request. The map
    /// stays the truth; the store takes its changes behind, on `flush_memory` and the task `spawn_memory_flush`
    /// runs, and answers a miss the request path fills before it reads the key.
    pub fn with_memory_store(self, store: Arc<dyn MemoryStore>, retention: Duration) -> Relay {
        let memory = SessionMemory::new(self.memory.cap(), self.memory.idle_ms())
            .with_store(store, retention.as_millis() as i64);
        Relay {
            memory: Arc::new(memory),
            ..self
        }
    }

    /// Writes every entry changed since the last flush that landed; the binary calls it once at shutdown,
    /// after the periodic task is joined.
    pub async fn flush_memory(&self) {
        self.memory.flush((self.clock)()).await;
    }

    /// Closes the body-task tracker and waits for every task already spawned under it, so a shutdown gives a
    /// body cut mid-stream the chance to publish its completion before the ledger and the bus close.
    pub async fn drain_bodies(&self) {
        self.bodies.close();
        self.bodies.wait().await;
    }

    /// Flushes every `every` and whenever the memory's overlay asks for one ahead of the tick, and once an
    /// hour drops the rows past the retention; aborted and joined at shutdown before the last flush.
    pub fn spawn_memory_flush(self: Arc<Self>, every: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(every);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut ticks: u64 = 0;
            loop {
                // The hourly purge counts ticks alone: a flush the overlay asked for says nothing about how
                // much time has passed, and counting it would run the purge early and ever earlier.
                let ticked = tokio::select! {
                    _ = interval.tick() => true,
                    () = self.memory.flush_wanted() => false,
                };
                self.flush_memory().await;
                if !ticked {
                    continue;
                }
                ticks += 1;
                let per_hour = (3_600 / every.as_secs().max(1)).max(1);
                if ticks.is_multiple_of(per_hour) {
                    self.memory.purge_store((self.clock)()).await;
                }
            }
        })
    }

    /// A keepalive probe: the recipe's headers and body, run through the same admission, selection, edit, and
    /// failover loop a real request takes, so the probe follows its pin and renews it as a real request would, and
    /// never moves it.
    pub async fn probe(&self, probe: Probe, mut request: Request) -> Response {
        request.extensions_mut().insert(probe);
        self.handle(request).await
    }
}

/// The request target as the caller sent it, its query among it.
pub(crate) fn target_of(parts: &Parts) -> String {
    parts
        .uri
        .path_and_query()
        .map_or("/", |target| target.as_str())
        .to_owned()
}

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

/// The relayed surface. A known path asked with an unsupported method answers an Anthropic-shaped 405 rather
/// than the 404 an unknown path gets, so a client can tell a wrong method from a wrong route.
pub fn router(relay: Arc<Relay>) -> Router {
    // The listing answers the caller's key with what its pool may route to, so a client that sizes its context
    // window by the id sees the `[1m]` twins. Layered apart, so the wrong method's answer is set inside the layer.
    let models = no_store_routes(
        Router::new()
            .route("/v1/models", get(crate::models::list))
            .route("/v1/models/{*id}", get(crate::models::show)),
    );
    let mut relayed = Router::new()
        .route("/api/hello", head(hello))
        .route("/api/ready", get(ready).head(ready))
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(messages))
        .merge(models);
    // Registered only where the relay holds a CA, so each method on the path keeps the unknown route's 404 on a
    // router without one. Merged ahead of the wrong method's fallback, which another method on the path then gets.
    if let Some(pem) = relay.feature_ca.clone() {
        relayed = relayed.merge(
            Router::new()
                .route("/v0/features/ca.pem", get(feature_ca))
                .with_state(pem),
        );
    }
    relayed
        .method_not_allowed_fallback(wrong_method)
        .fallback(unknown_route)
        .with_state(relay)
}

/// The native client probes this before it sends anything and ignores the answer.
async fn hello() -> StatusCode {
    StatusCode::OK
}

/// The public half alone, so the download reads no key.
async fn feature_ca(State(pem): State<Bytes>) -> Response {
    ([(header::CONTENT_TYPE, "application/x-pem-file")], pem).into_response()
}

/// Readiness, as the image's health check and an orchestrator read it: 200 while the router task, the ledger
/// consumer and the store are alive, 503 naming what died. `/api/hello` stays the liveness answer.
async fn ready(State(relay): State<Arc<Relay>>) -> Response {
    let dead = relay
        .readiness
        .as_ref()
        .map_or_else(Vec::new, |source| source());
    if dead.is_empty() {
        return (StatusCode::OK, Json(json!({ "ready": true }))).into_response();
    }
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({ "ready": false, "dead": dead })),
    )
        .into_response()
}

async fn unknown_route() -> Response {
    NOT_FOUND.response(&new_request_id())
}

/// The answer of each router of the proxy listener to a known path asked with a method that the path does not serve.
async fn wrong_method() -> Response {
    METHOD_NOT_ALLOWED.response(&new_request_id())
}

/// `routes` with the relay's answer to a wrong method and with `Cache-Control: no-store` on each of its answers. The
/// fallback goes on ahead of the layer, so the wrong method's answer carries `no-store` too.
pub fn no_store_routes<S>(routes: Router<S>) -> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    routes
        .method_not_allowed_fallback(wrong_method)
        .layer(map_response(no_store_answer))
}

async fn messages(State(relay): State<Arc<Relay>>, request: Request) -> Response {
    relay.handle(request).await
}

impl Relay {
    async fn handle(&self, request: Request) -> Response {
        let received_at = (self.clock)();
        let probe = request.extensions().get::<Probe>().cloned();
        let count_tokens = request.uri().path().ends_with("/count_tokens");
        let trace = Trace {
            bus: self.bus.clone(),
            request_id: new_request_id(),
            received_at,
            kind: if probe.is_some() {
                Kind::Probe
            } else if count_tokens {
                Kind::CountTokens
            } else {
                Kind::Inference
            },
            probe_generation: probe.as_ref().map(|p| p.key_generation),
            held: Arc::new(Mutex::new(None)),
            facts_best_effort: Arc::new(AtomicBool::new(false)),
            clock: self.clock.clone(),
            bodies: self.bodies.clone(),
            completion: Arc::new(Mutex::new(None)),
            last_fact: Arc::new(Mutex::new(None)),
            shutdown_mark: self.shutdown_mark.clone(),
        };
        let (parts, body) = request.into_parts();
        let original = parts.extensions.get::<OriginalHead>();
        // The snapshot is pinned for the whole request: the key, the pool, and the candidates all come from one
        // registry, and a write that lands mid-request is seen by the next request.
        let snapshot = self.router.snapshot();
        let admitted = key::authenticated(&snapshot, probe.as_ref(), &parts.headers, received_at);
        let (key, presented) = match admitted {
            Ok(admitted) => admitted,
            Err(failure) => {
                return self
                    .refused_before_body(&trace, None, &parts.headers, 0, false, failure, None)
                    .await;
            }
        };
        self.note_key_use(&key, presented, probe.is_some()).await;
        let capture_hours = snapshot
            .body_capture_hours(&key)
            .min(self.limits.body_capture_max_hours);
        let client_version = crate::drift::client_version(&parts.headers);
        let retired = presented == Presented::Retired;
        let client = match key::admitted_client(&parts.headers, &key) {
            Ok(client) => client,
            Err(failure) => {
                return self
                    .refused_before_body(
                        &trace,
                        Some(&key),
                        &parts.headers,
                        capture_hours,
                        retired,
                        failure,
                        client_version.as_deref(),
                    )
                    .await;
            }
        };
        let pool = snapshot.pool(&key.pool_id);
        let failover = pool.map(|p| p.failover).unwrap_or_default();
        // The body goes with the event only where the assembler or the engine can keep it. The policy is read with no
        // validation, and the engine checks more than this test does, so it may still drop a body that the test let
        // through. A registry write that lands between this request's snapshot and the engine's read can turn the
        // warming on for a request whose body stayed here, and the engine then arms no recipe until the agent's next
        // request.
        let keeps_body = capture_hours > 0
            || (trace.kind == Kind::Inference
                && key.companion_permissions.keepalive
                && pool.is_some_and(|pool| {
                    serde_json::from_str::<serde_json::Value>(&pool.keepalive_json).is_ok_and(
                        |policy| policy.get("enabled") == Some(&serde_json::Value::Bool(true)),
                    )
                }));
        // Declared ahead of the read, so a refusal inside it releases the permit and the reservation where the
        // read leaves them: the permit once the read ends, the reservation with the request.
        let mut read_permit = None;
        let mut reservation = None;
        let reserved = self.reserve_read(
            &parts.headers,
            &key,
            trace.kind,
            &mut read_permit,
            &mut reservation,
        );
        let body_read = match reserved {
            Ok(client_gzip) => self
                .read_body(
                    body,
                    client_gzip,
                    trace.kind,
                    &mut read_permit,
                    &mut reservation,
                )
                .await
                .map(|raw| (raw, client_gzip)),
            Err(failure) => Err(failure),
        };
        let body_read = body_read.and_then(|(raw, client_gzip)| {
            // A body of many tiny elements builds a tree far larger than itself, so the count is read off the bytes
            // before the first parse.
            let elements = element_count(&raw, MAX_BODY_ELEMENTS);
            if elements > MAX_BODY_ELEMENTS {
                return Err(relay_failure(&RelayError::BodyTooManyElements));
            }
            // The parser reads an object whose first key is serde_json's private `RawValue` key as the JSON of that
            // key's string, so the tree that the checks below read would differ from the bytes that leave.
            if reserved_first_key(&raw) {
                return Err(relay_failure(&RelayError::BodyReservedKey));
            }
            // The parsed tree is held from here to the guardrail step, across the catalog's lookup, so the budget
            // counts it before it is built and a budget that cannot grant it refuses here.
            let tree_bytes = elements as u64 * TREE_BYTES_PER_ELEMENT;
            let tree_budget = if reservation.is_some() {
                // The body's reservation holds `raw.len()` here, after the shrinks of the read. Above the whole
                // budget no wait makes room for the body and its tree, so the refusal is for good.
                if raw.len() as u64 + tree_bytes > self.limits.body_budget_bytes {
                    return Err(body_over_budget());
                }
                Some(
                    self.body_budget
                        .try_reserve(tree_bytes)
                        .ok_or_else(body_budget_exhausted)?,
                )
            } else {
                None
            };
            Ok((raw, client_gzip, tree_budget))
        });
        let (raw, client_gzip, tree_budget) = match body_read {
            Ok(read) => read,
            Err(failure) => {
                return self
                    .refused_before_body(
                        &trace,
                        Some(&key),
                        &parts.headers,
                        capture_hours,
                        retired,
                        failure,
                        client_version.as_deref(),
                    )
                    .await;
            }
        };
        // Each lookup below walks the raw body's top-level object itself and holds no table of its members, but for
        // the repeat check, which keeps the keys that it has read.
        let members = phoebis_cch::TopLevelMembers::read(&raw);
        // The tree lives to the guardrail step and no further: it is dropped before the observation waits on the bus.
        let (facts, tree) = BodyFacts::read_with_tree(&members);
        // The member's presence under any value, where `credit_digest` reads a string alone, so a token of another
        // type still meets the leg's cut.
        let credit_token_member = tree
            .as_ref()
            .is_some_and(|root| root.get(RepeatedMember::CreditToken.path()).is_some());
        let tree = (tree, tree_budget);
        let auto_mode = facts.shape.safeguards.then_some(AutoMode::Server);
        let stream = wants_stream(&members);
        // Read after the body, so the refusal's row carries the request's shape, and before the first fact is
        // published, so no probe is paid for and no request is accepted that the ledger cannot record while its
        // writer is behind. The refusal's own facts go best-effort: the bus queue fills behind a writer that
        // stopped draining, and a 503 that waited for it would hold the very client it is meant to release.
        let behind = self.ledger_standing(&trace, true);
        // Each top-level member is refused where the body spells it twice: admission and the body edit act on the
        // first spelling of a member, and a last-wins parser upstream would act on the second, which reaches the
        // wire untouched. The billing line's path counts as well: the drift check and its placeholder exemption
        // read the first `system` and the first `text` of its first block, so a second spelling would carry a hash
        // nothing verified. So does `metadata.user_id`, the one `metadata` member the relay reads and splices the
        // account into. Refused whole rather than repaired: the caller's body is not edited on its way through. A
        // scan that could not finish proves nothing about the members past where it stopped, so it refuses as
        // well. Behind them a body that the parse cannot read is refused: the walk checks no grammar, so each later
        // reader of it would meet bytes that no parser read.
        let repeated = repeated_member(&members);
        let refusal = if behind {
            Some(RelayError::LedgerBehind)
        } else {
            match repeated {
                Ok(Some(error)) => Some(error),
                Err(phoebis_cch::CchError::TooDeep(_)) => Some(RelayError::BodyTooDeep),
                Err(error) => Some(RelayError::Cch(error)),
                Ok(None) => tree.0.is_none().then_some(RelayError::UnreadableBody),
            }
        };
        // Read once, for both observations and the climb that reads the request class, and reused on every attempt
        // of this request.
        let hints = ClientHints::read(&parts.headers);
        let auxiliary = crate::identity::is_auxiliary(hints.request_class.as_deref());
        let cache_ttl_policy = pool
            .map(|p| CacheTtlPolicy::from_json(&p.cache_ttl_json))
            .unwrap_or_default();
        let markerless = if matches!(trace.kind, Kind::Inference | Kind::Probe)
            && cache_ttl_policy.inject_when_absent
            && !auxiliary
        {
            Markerless::TakesTheMember
        } else {
            Markerless::GoesAsSent
        };
        // One fact for the selection and for the request's row: the body's own marker, or the one the policy adds to
        // a body that carries none.
        let marker = facts.markers_ttl_ms.is_some()
            || (cache_ttl_policy.enabled && markerless == Markerless::TakesTheMember);
        let identified = refusal.map_or_else(|| identify(&parts.headers, &members, client), Err);
        let mut identity = match identified {
            Ok(identity) => identity,
            Err(error) => {
                drop(tree);
                trace
                    .observed(Observed {
                        auto_mode,
                        body: raw.clone(),
                        body_capture_hours: capture_hours,
                        cache_marker: marker,
                        chains: &Chains::default(),
                        client: client_facts(&parts.headers, &hints, None, Some(&facts)),
                        fallback_digest: facts.credit_digest,
                        guardrail_id: None,
                        guardrails: Vec::new(),
                        headers: &parts.headers,
                        identity: None,
                        inflated: true,
                        keeps_body,
                        key: Some(&key),
                        presented_retired: retired,
                        shape: facts.shape.clone(),
                        stream,
                    })
                    .await;
                return self
                    .refused(
                        &trace,
                        0,
                        relay_failure(&error),
                        Some(&key),
                        None,
                        client_version.as_deref(),
                    )
                    .await;
            }
        };
        // The resolved name is substituted before anything downstream reads it, so the observed event, the
        // routing decision, and the ledger agree.
        identity.canonical_model = self.catalog.canonical_for(&identity.folded_model).await;
        // The previous answer's report may still sit in the router task's queue when the client's next turn
        // arrives within milliseconds; the climb reads the map directly, so it waits, bounded, for that report
        // to land.
        let boundaries = &facts.chains.message_boundaries[..];
        let applied = self.router.applied_report();
        if let Some(session_id) = identity.session_id.as_deref() {
            if let Some(seq) =
                self.pending_reports
                    .pending(&key.id, key.created_at, session_id, applied)
            {
                let deadline = tokio::time::Instant::now() + PENDING_REPORT_WAIT;
                if self.router.wait_for_report(seq, deadline).await {
                    self.pending_reports
                        .remove_if(&key.id, key.created_at, session_id, seq);
                }
            }
        }
        climb(
            &mut identity,
            &key.id,
            key.created_at,
            boundaries,
            hints.request_class.as_deref(),
            &self.router,
        );
        let class = TurnClass::of(hints.request_class.as_deref());
        crate::facts::note_entrypoint_disagreement(
            &trace.request_id,
            identity.entrypoint.as_deref(),
            facts.entrypoint.as_deref(),
        );
        // Before the facts are published and before any account is read: a block is a refusal the operator asked
        // for, so no selection, pin or window sees the request. A probe is the router's own traffic and is never
        // evaluated, and a key without guardrails pays the one lookup and builds no facts.
        let set = snapshot.guardrails_for(&key);
        let evaluation = if trace.kind == Kind::Probe || set.is_empty() {
            Evaluation::default()
        } else {
            let headers = HeaderMapLookup::new(&parts.headers, original);
            let user_agent =
                crate::identity::user_agent_of(&parts.headers).map(phoebis_bus::user_agent_cut);
            let request = RequestFacts {
                kind: trace.kind.as_str(),
                request_class: hints.request_class.as_deref(),
                agent_type: hints.agent_type.as_deref(),
                client: identity.client.as_str(),
                model: &identity.canonical_model,
                user_agent,
                headers: &headers,
                body: tree.0.as_ref(),
            };
            evaluate_all(set.iter().map(Arc::as_ref), &request)
        };
        drop(tree);
        let guardrails: Vec<GuardrailMatch> = evaluation
            .matched
            .iter()
            .map(|m| GuardrailMatch {
                id: m.id.clone(),
                position: m.position,
                blocked: m.blocked,
            })
            .collect();
        let guardrail_id = evaluation.blocked.map(|i| guardrails[i].id.clone());
        let client = client_facts(&parts.headers, &hints, Some(&identity), Some(&facts));
        let classifier = client.classifier.is_some();
        trace
            .observed(Observed {
                auto_mode,
                body: raw.clone(),
                body_capture_hours: capture_hours,
                cache_marker: marker,
                chains: &facts.chains,
                client,
                fallback_digest: facts.credit_digest,
                guardrail_id: guardrail_id.clone(),
                guardrails,
                headers: &parts.headers,
                identity: Some(&identity),
                inflated: true,
                keeps_body,
                key: Some(&key),
                presented_retired: retired,
                shape: facts.shape.clone(),
                stream,
            })
            .await;
        if let Some(id) = guardrail_id {
            // The routes refuse a name that carries one of the client's phrases, but a stored row can predate that
            // rule. "model:" or "OAuth token has been revoked" in a 403's message would start the client's own
            // handling, so the id stands in for a stored name that carries any phrase of the list.
            let name = snapshot
                .guardrails()
                .name_of(&id)
                .filter(|name| phoebis_guardrails::client_phrase(name).is_none())
                .unwrap_or(&id)
                .to_string();
            tracing::debug!(
                request_id = %trace.request_id,
                key = %key.id,
                guardrail = %id,
                "a guardrail blocked the request"
            );
            // Unlike the auth, body, route and client-gate faults, which the relay answers before it parses the
            // request or resolves a key, a block holds the facts a decision record needs, so it records one as the
            // drift and contract refusals do. The record is try-sent, so a full router queue drops it rather than
            // delaying the 403.
            self.router.record_refusal(
                RefusedRequest {
                    request_id: trace.request_id.clone(),
                    attempt: 1,
                    seq: 1,
                    at: (self.clock)(),
                    key_id: key.id.clone(),
                    key_generation: key.created_at,
                    agent_id: identity.agent_id.clone(),
                    parent_agent_id: None,
                    session_id: identity.session_id.clone(),
                    request_class: hints.request_class.clone(),
                    canonical_model: identity.canonical_model.clone(),
                    lane: LaneFacts::default(),
                    flags: RequestFlags {
                        count: trace.kind == Kind::CountTokens,
                        probe: trace.kind == Kind::Probe,
                        ..RequestFlags::default()
                    },
                    chain: ChainFacts::default(),
                    attempted: Vec::new(),
                    holds: Vec::new(),
                    client: identity.class,
                    client_version: client_version.clone(),
                },
                RefusalFacts {
                    kind: "guardrail",
                    code: GUARDRAIL_BLOCKED,
                    reason: name.clone(),
                },
            );
            return self
                .refused(
                    &trace,
                    0,
                    relay_failure(&RelayError::GuardrailBlocked { name }),
                    Some(&key),
                    Some(&identity),
                    client_version.as_deref(),
                )
                .await;
        }
        let client_class = identity.class;
        let candidates = match resolve(
            &snapshot,
            &key,
            &identity.canonical_model,
            &identity.folded_model,
        ) {
            Ok(candidates) => candidates,
            Err(ResolveError::ModelNotAllowed) => {
                return self
                    .refused(
                        &trace,
                        0,
                        MODEL_NOT_ALLOWED,
                        Some(&key),
                        Some(&identity),
                        client_version.as_deref(),
                    )
                    .await
            }
        };
        // The contract: a Claude Code request carries what the router reads of it, or is refused before an account
        // is chosen. The gate answered any other client before the body was read, so no class is judged here. After
        // resolve, so a refused model is answered first, and before the drift checks, so a missing line is never a
        // drift. Every kind is judged for the version and the session header, and an inference request for the
        // other five items too. Behind the items every kind is judged for the headers that take one value: the hints,
        // the ids and the client's class above read a header's first line and read a value outside visible ASCII as
        // absent, so a request that repeats such a header or sends such a value is refused rather than relayed under
        // facts read apart from what it carries. Standing behind each earlier refusal, the check leaves the code of
        // each request that one of them refuses.
        let breach = contract_gap(
            &parts.headers,
            &identity,
            &facts,
            &hints,
            client_version.as_deref(),
            trace.kind,
        )
        .map(ContractBreach::Item)
        .or_else(|| {
            single_value_fault(&parts.headers)
                .map(|(header, fault)| ContractBreach::Header(header, fault))
        });
        if let Some(breach) = breach {
            let refusal = self.contract_refusal(
                breach,
                &parts.headers,
                &trace,
                &key,
                &identity,
                hints.request_class.as_deref(),
                client_version.as_deref(),
            );
            return self
                .refused(
                    &trace,
                    0,
                    refusal,
                    Some(&key),
                    Some(&identity),
                    client_version.as_deref(),
                )
                .await;
        }
        // The contract refuses a `metadata.user_id` whose text is no object, or an object read to its end with no key
        // at its top level, and each other departure from the client's form is refused here, before an account is
        // chosen: the splice edits the search's one match, so a second key would travel as the caller wrote it beside
        // the account's credential, and a match at another place or a span that is not the whole value would have the
        // splice write over other bytes.
        let departure = match identity.user_id {
            UserIdForm::RepeatedKey => Some(BodyMember::Repeated(RepeatedMember::AccountUuid)),
            UserIdForm::Departs => Some(BodyMember::UserIdForm),
            UserIdForm::Stock | UserIdForm::NoKey => None,
        };
        if let Some(member) = departure.filter(|_| trace.kind == Kind::Inference) {
            return self
                .refused(
                    &trace,
                    0,
                    relay_failure(&RelayError::BodyShape(member)),
                    Some(&key),
                    Some(&identity),
                    client_version.as_deref(),
                )
                .await;
        }
        // A separate field from `restore`: every client inference request of a conversation gets one, because the
        // diagnostics member the option forces names the previous answer in that conversation whoever sent it.
        // Keyed on the client's own session id, which the contract guarantees of an inference request. The key is an
        // inference's alone. A probe is no turn of its conversation, so it reads nothing under the key and leaves the
        // entry as its turn left it, and its answer is never remembered: the id that the probe was given belongs to
        // the turn it replayed, and recording it would make the next real turn name a probe. A count_tokens request
        // has no slot for either, so it is neither read nor remembered. Dispatch reads the key to look up the
        // previous request id per account, and the response half writes the upstream's `request-id` and message id
        // back under it. What lands on the billing line stays gated on `restore` being `Some`.
        let memory_key = match trace.kind {
            Kind::Inference => identity.session_id.as_deref().map(|session| {
                MemoryKey::for_session(&key.id, key.created_at, session, &identity.agent_id)
            }),
            _ => None,
        };
        // The one store read of the request path, ahead of the entry's write: a miss after a restart or an
        // eviction is filled from tier 2 here, on the blocking pool, so no worker blocks on SQLite for it, and the
        // write lands on the restored entry, so the leg's lookup of the previous request id finds it.
        if let Some(key) = memory_key.as_ref() {
            self.memory.restore(key, received_at).await;
        }
        // Claude Code's inference requests and their probes alone: a probe replays its turn's head and body, so it is
        // read by the same rules and leaves with what the upstream saw on the turn. A token count has no line to
        // fill, and a body without the block is relayed as sent and gets no client request id either. The contract
        // admitted the version, so it lands in the line as the client spelled it.
        let restore = match client_version.as_deref() {
            Some(version)
                if matches!(trace.kind, Kind::Inference | Kind::Probe)
                    && facts.line == AttributionLine::Present =>
            {
                // An inference looks the value up per account in the failover loop. A probe takes the value that its
                // marker carries and reads no session memory, since the answer of its turn recorded the turn's own
                // request id on the account, and the class rule is not read for it, since the turn's leg applied the
                // rule before it wrote the value.
                let prev_req = match &probe {
                    Some(probe) => probe
                        .prev_req
                        .clone()
                        .map_or(PrevReqSource::Off, PrevReqSource::Kept),
                    None if restores_prev_req(hints.request_class.as_deref(), &parts.headers) => {
                        PrevReqSource::Memory
                    }
                    None => PrevReqSource::Off,
                };
                if let Some(key) = memory_key.as_ref() {
                    self.memory
                        .touch(key, hints.prompt_id.as_deref(), received_at);
                }
                // The recorded first-party heads show both items on a request of the class `main` alone, and the
                // other classes pair the header with values that the request does not give.
                let main = class == TurnClass::Main;
                Some(RestoreContext {
                    cli_version: version.to_string(),
                    request_class_header: main
                        && from_build(version, FIRST_PARTY_REQUEST_CLASS_FROM),
                    tool_provenance_beta: main && from_build(version, TOOL_PROVENANCE_FROM),
                    prompt_units: facts.prompt_units.clone(),
                    prompt_id: hints.prompt_id.clone(),
                    prev_req,
                })
            }
            _ => None,
        };
        // The stamp and the suffix depend on the body, the client's version and the prompt units alone, so both are
        // judged once here, after the key's client and model checks and before any account is selected; a leg never
        // meets them, and the refusal's row keeps the model, the session and the agent. The hash goes first, so a
        // stamp only the decoded walk reaches is refused before the suffix's stamp gate reads past it. Only a
        // stamped line is judged for its suffix; a reduced-shape line has its missing fields restored instead.
        let (stamped, client_hash, drifted) = match crate::body::stamp_of(&members) {
            Ok(stamp) => (
                !matches!(stamp, Stamp::None),
                stamp.is_client_hash(),
                crate::body::drift_of(&raw, stamp),
            ),
            Err(error) => (false, false, Err(error)),
        };
        let drifted = drifted.map(|hash| {
            hash.or_else(|| {
                let context = restore.as_ref().filter(|_| stamped)?;
                crate::body::version_drift(
                    facts.cc_version.as_deref(),
                    VersionCheck {
                        client_version: &context.cli_version,
                        prompt_units: &context.prompt_units,
                    },
                )
            })
        });
        let stamp = match drifted {
            Ok(None) => None,
            Ok(Some(kind)) => Some(self.drift_refusal(
                kind,
                facts.resumed,
                &parts.headers,
                &trace,
                &key,
                &identity,
                client_version.as_deref(),
            )),
            Err(error) => Some(LocalRefusal::from(relay_failure(&error))),
        };
        if let Some(refusal) = stamp {
            return self
                .refused(
                    &trace,
                    0,
                    refusal,
                    Some(&key),
                    Some(&identity),
                    client_version.as_deref(),
                )
                .await;
        }
        // The pool's switch alone; a request with no pool reads off. A `count_tokens` request never gets it, since
        // its public schema has no slot for the beta or the member to land in.
        let cache_diagnostics_on = pool.is_some_and(|p| p.cache_diagnostics);
        // Mirrors the client's own gate: the member and its beta go only where the client cached and sent tools,
        // so a helper that shares no prefix with its conversation never reports a false miss. The markers are the
        // client's, read before the cache TTL policy's rewrite, so a body the policy gives a member stays
        // member-less. An empty `tools` array is no tools list.
        let diagnostics = cache_diagnostics_on
            && trace.kind != Kind::CountTokens
            && facts.markers_ttl_ms.is_some()
            && facts.shape.tool_count >= 1;
        // The same raw lookup `insert_diagnostics` makes, so the recorded source and the edit never disagree.
        let client_diagnostics =
            trace.kind != Kind::CountTokens && members.object_member_span("diagnostics").is_some();
        // The markers and the tools gate the cache member alone, so this gate reads neither.
        let thinking_diagnostics = pool.is_some_and(|p| p.thinking_diagnostics)
            && trace.kind != Kind::CountTokens
            && facts
                .shape
                .thinking_type
                .as_deref()
                .is_some_and(|kind| kind != "disabled");
        let portability = facts.portability;
        let target = target_of(&parts);
        let fallback_ms = self.limits.cooldown_fallback.as_millis() as i64;
        tracing::debug!(
            agent = %identity.agent_id,
            key = %key.id,
            model = %identity.canonical_model,
            request = %trace.request_id,
            session = ?identity.session_id,
            "relaying a Messages request",
        );
        // Read once and reused on every attempt of this request: the lane does not change across a failover.
        let lane = crate::lane::lane_of(&identity.canonical_model, &facts, hints.per_turn_effort);
        let deadline = (self.limits.head_timeout > ATTEMPT_DEADLINE_MARGIN).then(|| {
            received_at + (self.limits.head_timeout - ATTEMPT_DEADLINE_MARGIN).as_millis() as i64
        });
        let admitted = Admitted {
            auxiliary,
            cache_ttl_policy,
            caller: &parts.headers,
            chains: &facts.chains,
            class,
            classifier,
            client_diagnostics,
            client_gzip,
            client_hash,
            client_version,
            credit_token_member,
            deadline,
            diagnostics,
            fallback_ms,
            fast: facts.shape.speed.as_deref() == Some("fast"),
            floor_held: AtomicBool::new(false),
            identity: &identity,
            key: &key,
            lane,
            marker,
            markerless,
            markers_ttl_ms: facts.markers_ttl_ms,
            memory_key,
            moves_pins: portability.is_portable() && trace.kind != Kind::Probe,
            original,
            pool_id: pool.map(|p| p.id.clone()),
            portability,
            raw: &raw,
            restore,
            retry_in_place: Duration::from_secs(failover.retry_in_place_seconds),
            target: &target,
            thinking_diagnostics,
            trace: &trace,
            wait_bound: deadline
                .unwrap_or(received_at + self.limits.head_timeout.as_millis() as i64),
        };
        let mut attempted: Vec<String> = Vec::new();
        // Every hold this request waited through, oldest first: carried onto the next selection so the
        // attempt that follows names the wait on its trace.
        let mut holds: Vec<HoldFacts> = Vec::new();
        let mut attempt: u8 = 0;
        // The request's head entry, registered before its first selection is enqueued so a request a mark names
        // always has one while it lives, and removed when this scope ends, whichever way the request ends. A count
        // carries no mark, so it registers none.
        let _head_entry = (trace.kind != Kind::CountTokens)
            .then(|| HeadEntry::registered(self.heads.clone(), &trace.request_id));
        // The request's end report, armed before its first selection is enqueued so a request dropped while the
        // selection waits still releases what it booked. A count and a probe book nothing, so neither arms one.
        let mut end_guard = (trace.kind == Kind::Inference).then(|| {
            EndGuard::armed(
                self.router.clone(),
                self.bodies.clone(),
                self.clock.clone(),
                trace.request_id.clone(),
            )
        });
        // Once per request: every selection of it hands the same estimate in.
        let body_tokens = body_tokens(&raw);
        // The selections asked for this request, the decision's `seq`: a hold and the placement after it are two
        // decisions of one wire attempt, and a retry in place or a refresh pass dispatches again under one.
        let mut selections: u32 = 0;
        // The accounts this request was held for once already. A freed slot is read, not reserved, so another
        // request can take it before the next selection; without this the same account could hold the request
        // again on every pass.
        let mut held_for: Vec<String> = Vec::new();
        // Set by the request's first hold and shared by every later one, so a pool of any size holds the request
        // one `retry_in_place` at most. Kept on both clocks: the slot wait sleeps on the runtime's and the reset
        // wait reads the relay's.
        let mut hold_deadline: Option<(tokio::time::Instant, i64)> = None;
        let retry_in_place_ms = phoebis_routing::saturating_ms(admitted.retry_in_place);
        // Whether a hold ran out, and whether any leg dialled: an untimed exhaustion reached through holds alone
        // is a pool at its cap, which frees on its own, not one only an operator can clear.
        let mut held_out = false;
        let mut dialed = false;
        // Whether a leg of this request marked its account for re-authentication, which a probe's exhaustion
        // answer names so the keepalive pauses under the authentication reason. Never cleared: a later leg's
        // failover of another kind does not undo the mark.
        let mut auth_marked = false;

        loop {
            let now = (self.clock)();
            // One deadline for the whole request, the climb's waits included: past it the pool is answered as
            // exhausted rather than selected again.
            if admitted.deadline.is_some_and(|deadline| now >= deadline) {
                ending(&mut end_guard, EXHAUSTED);
                return self
                    .exhausted(
                        &admitted,
                        attempt,
                        &Exhaustion::Untimed,
                        now,
                        false,
                        auth_marked,
                    )
                    .await;
            }
            selections += 1;
            // Read once per selection, so the leg cuts the token against the issuer that the selection read.
            let credit = facts
                .credit_digest
                .and_then(|digest| self.credits.issuer(&digest, now));
            let answer = match self
                .router
                .select(SelectRequest {
                    request_id: trace.request_id.clone(),
                    // The pass loop of `dispatch_to` increments the counter before it publishes, so the attempt
                    // this decision dispatches is the next one.
                    attempt: u32::from(attempt) + 1,
                    seq: selections,
                    key_id: key.id.clone(),
                    key_generation: key.created_at,
                    agent_id: identity.agent_id.clone(),
                    session_id: identity
                        .session_id
                        .clone()
                        .expect("the contract admits no request without a session id"),
                    canonical_model: identity.canonical_model.clone(),
                    folded_model: identity.folded_model.clone(),
                    candidates: candidates.clone(),
                    portability,
                    bind_cause: facts.bind_cause.clone(),
                    credit_account: credit.clone(),
                    attempted: attempted.clone(),
                    now,
                    received_at: trace.received_at,
                    fallback_ms,
                    revision: snapshot.revision,
                    probe: probe.as_ref().map(|p| p.holder.clone()),
                    count: admitted.trace.kind == Kind::CountTokens,
                    request_class: hints.request_class.clone(),
                    context_compacted: hints.context_compacted.is_some(),
                    boundaries: facts.chains.message_boundaries.clone(),
                    client: client_class,
                    entrypoint: identity.entrypoint.clone(),
                    static_boundaries: facts.chains.static_boundaries.clone(),
                    marker: admitted.marker,
                    parent_agent_id: identity.parent_agent_id.clone(),
                    failed_over: None,
                    pin_ended: false,
                    keepalive_stopped: false,
                    holds: holds.clone(),
                    dialed,
                    held_out,
                    lane: admitted.lane.clone(),
                    fast: admitted.fast,
                    classifier: admitted.classifier,
                    body_tokens,
                    // The store reads an empty word back as none, so the live pin carries none as well and
                    // reads the same before a restart as after it.
                    effort: facts.shape.effort.clone().filter(|e| !e.is_empty()),
                })
                .await
            {
                Ok(answer) => answer,
                Err(_) => {
                    ending(&mut end_guard, REFUSED);
                    return self
                        .refused_admitted(&admitted, attempt, ROUTER_UNAVAILABLE)
                        .await;
                }
            };
            let selection = match answer.result {
                SelectResult::Selected(selection) => selection,
                // The key the request was admitted on left the registry, or another key took its id, before the
                // selection ran: the answer is the one admission gives a key the registry does not hold, so a
                // request and a probe agree.
                SelectResult::Refused(Refusal::Key(refusal)) => {
                    tracing::debug!(%refusal, key = %key.id, "a request's key was refused after admission");
                    ending(&mut end_guard, REFUSED);
                    return self.refused_admitted(&admitted, attempt, KEY_REFUSED).await;
                }
                // The registry moved after admission and no longer admits this request; the answer is the one the
                // current registry would have given at admission.
                SelectResult::Refused(Refusal::Resolve(ResolveError::ModelNotAllowed)) => {
                    ending(&mut end_guard, REFUSED);
                    return self
                        .refused_admitted(&admitted, attempt, MODEL_NOT_ALLOWED)
                        .await;
                }
                SelectResult::Exhausted(exhaustion) => {
                    ending(&mut end_guard, EXHAUSTED);
                    return self
                        .exhausted(
                            &admitted,
                            attempt,
                            &exhaustion,
                            now,
                            held_out && !dialed,
                            auth_marked,
                        )
                        .await;
                }
                // A slot freed within the bound lets the next selection place there; past it the account is
                // attempted and the next selection looks elsewhere.
                SelectResult::Held(mut hold) => {
                    let reset = match hold.reason {
                        // A slowed pin waits to its deadline before its head, under the request's `wait_bound` alone,
                        // and selects again with the hold on the request, which answers no second one. The hold is its
                        // own stage: it starts no retry bound and passes no account over, so a slot or reset wait after
                        // it keeps its whole bound and a pool that exhausts after it answers as it would have without
                        // it.
                        HoldReason::SlowDown => {
                            let started = tokio::time::Instant::now();
                            let waited = self
                                .wait_out(
                                    hold.until.unwrap_or(now),
                                    Some(admitted.wait_bound),
                                    &answer.cancel,
                                    None,
                                )
                                .await;
                            hold.held_ms = started.elapsed().as_millis() as u64;
                            hold.ran_out = matches!(waited, Waited::Deadline);
                            holds.push(hold);
                            trace.waited(&holds);
                            continue;
                        }
                        // A moved pin's request waits for the head of the request that carried the move, inside the
                        // relay, which owns both streams: the waiter wakes at that request's final answer, past any
                        // retry in place or replay, or when it ends without one, and never polls the routing. The hold
                        // is its own stage, as the slow-down's is.
                        HoldReason::Rewrite => {
                            let started = tokio::time::Instant::now();
                            // No entry means the request it waits for ended before this selection, so there is no head
                            // to wait for and the waiter goes out at once, as one the sender's drop woke does.
                            let first = hold
                                .waits_for
                                .as_deref()
                                .and_then(|first| head_of(&self.heads, first));
                            let waited = match first {
                                Some(mut head) => {
                                    self.wait_out(
                                        hold.until.unwrap_or(now),
                                        Some(admitted.wait_bound),
                                        &answer.cancel,
                                        Some(&mut head),
                                    )
                                    .await
                                }
                                None => Waited::Head,
                            };
                            hold.held_ms = started.elapsed().as_millis() as u64;
                            hold.ran_out = matches!(waited, Waited::Cleared | Waited::Deadline);
                            holds.push(hold);
                            trace.waited(&holds);
                            continue;
                        }
                        HoldReason::Reset => true,
                        HoldReason::Cap => false,
                    };
                    let account_id = hold.account_id.clone();
                    // The account had its one hold of this request, or the request's one bound has passed: at its
                    // cap it is passed over as one whose wait ran out.
                    if held_for.contains(&account_id)
                        || hold_deadline.is_some_and(|(at, _)| tokio::time::Instant::now() >= at)
                    {
                        held_out = true;
                        attempted.push(account_id);
                        continue;
                    }
                    let started = tokio::time::Instant::now();
                    let (hold_deadline, hold_bound) = *hold_deadline.get_or_insert_with(|| {
                        (
                            tokio::time::Instant::now() + admitted.retry_in_place,
                            now.saturating_add(retry_in_place_ms),
                        )
                    });
                    // A spent window about to reset: the request sleeps to the hold's end, the later of the reset and
                    // the cooldown's end, or to its one bound or its `wait_bound` when one of those comes first, and
                    // selects again with the account still open to it, so the pin renews in place. A wait the bound
                    // cut short, or one the account left during, passes the account over. A hold that ends at or past
                    // `wait_bound` is refused and the account passed over, and the selection that follows tries a
                    // sibling as the retry-in-place path does: where the head timeout is the bound the wait could not
                    // end inside the head guard, and under the shipped 600 s guard `wait_bound` is the request's
                    // `deadline`, at which the loop head answers the pool exhausted.
                    if reset {
                        if hold.until.is_some_and(|until| until >= admitted.wait_bound) {
                            held_out = true;
                            attempted.push(account_id);
                            continue;
                        }
                        let end = admitted.wait_bound.min(hold_bound);
                        let waited = self
                            .wait_out(hold.until.unwrap_or(now), Some(end), &answer.cancel, None)
                            .await;
                        hold.held_ms = started.elapsed().as_millis() as u64;
                        hold.ran_out = matches!(waited, Waited::Deadline);
                        holds.push(hold);
                        trace.waited(&holds);
                        held_for.push(account_id.clone());
                        if !matches!(waited, Waited::Cleared) {
                            attempted.push(account_id);
                        }
                        continue;
                    }
                    let freed = self
                        .router
                        .in_flight()
                        .wait_for_slot(&account_id, failover.in_flight_cap, hold_deadline)
                        .await;
                    // Measured here, the one place that knows: the trace of the attempt that follows names the
                    // wait, and so does the completion when no attempt follows.
                    hold.held_ms = started.elapsed().as_millis() as u64;
                    hold.ran_out = !freed;
                    // The admission dispatches the request, so the selection that follows moves the pin's last
                    // dispatch here and the slot wait never joins the pin's next gap. A wait that ran out leaves the
                    // account and names no end.
                    if freed {
                        hold.until = Some((self.clock)());
                    }
                    holds.push(hold);
                    trace.waited(&holds);
                    held_for.push(account_id.clone());
                    if !freed {
                        held_out = true;
                        attempted.push(account_id);
                    }
                    continue;
                }
            };
            attempted.push(selection.account.id.clone());
            let usage_based = self.router.snapshot().usage_based(&selection.account.id);
            dialed = true;
            match self
                .dispatch_to(
                    &admitted,
                    &selection,
                    credit.as_ref(),
                    selections,
                    &answer.cancel,
                    answer.ticket,
                    answer.funding_ordinal,
                    usage_based,
                    &mut attempt,
                    &mut end_guard,
                )
                .await
            {
                Leg::AtCap => {
                    ending(&mut end_guard, EXHAUSTED);
                    return self
                        .exhausted(
                            &admitted,
                            attempt,
                            &Exhaustion::Untimed,
                            now,
                            false,
                            auth_marked,
                        )
                        .await;
                }
                Leg::FailOver {
                    auth_marked: marked,
                } => {
                    auth_marked |= marked;
                    continue;
                }
                Leg::Respond(mut response) => {
                    // Stamped here rather than where the upstream's head is read, so an answer the relay built
                    // itself after the selection carries the attempt's account kind and class too, the facts the
                    // ledger files the attempt's funding from.
                    if let Some(outcome) = response.extensions_mut().get_mut::<RelayOutcome>() {
                        outcome.account_kind = Some(selection.account.kind);
                        outcome.usage_based = usage_based;
                    }
                    return response;
                }
            }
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
    async fn dispatch_to(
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
        // The admission pinned this pool's policy and the row's attribution; a selection on a newer revision
        // resolved the key's current pool, so a key moved between the two would dispatch under one pool's policy
        // on another's member. Refused with the router's own 503 and a one-second retry: the next request admits
        // under the new pool.
        if admitted.pool_id.as_deref() != Some(selection.pool_id.as_str()) {
            tracing::warn!(
                key = %admitted.key.id,
                admitted_pool = ?admitted.pool_id,
                selected_pool = %selection.pool_id,
                obstacle = "pool_moved",
                "the key moved between pools after admission, so the request is refused"
            );
            let mut outcome = admitted.outcome("", 0, *attempt, false, None, None);
            outcome.obstacle = Some(ProbeObstacle::PoolMoved);
            ending(end_guard, REFUSED);
            return Leg::Respond(
                self.answer_failure(admitted.trace, pool_moved_failure(), outcome)
                    .await,
            );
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
        // it names, so this is read once rather than through the closure below.
        let account_uuid = match admitted.trace.kind {
            Kind::CountTokens => None,
            Kind::Inference | Kind::Probe => credential.account_uuid.clone(),
        };
        let uuid_edit = match admitted.trace.kind {
            // The public `count_tokens` schema carries no `metadata` member and the upstream refuses unknown
            // top-level ones, so there is no slot the account identity could go in. It is not billed either, so
            // nothing is lost by leaving the body without it.
            Kind::CountTokens => AccountUuidEdit::Keep,
            // An API-key leg carries the empty uuid the native client writes on an API key. An OAuth leg carries
            // the account's own, and one whose credential names none leaves the member as sent.
            Kind::Inference | Kind::Probe if account.kind == AccountKind::ApiKey => {
                AccountUuidEdit::Blank
            }
            Kind::Inference | Kind::Probe => account_uuid
                .as_deref()
                .map_or(AccountUuidEdit::Keep, AccountUuidEdit::Splice),
        };
        let memory_key = admitted.memory_key.as_ref();
        let canonical_model = &admitted.identity.canonical_model;
        // Session memory tracks a repeat of the same wire spelling, not the resolved identity: a resolution
        // landing between two requests for the same spelling must not make the second look like a fresh one.
        let folded_model = &admitted.identity.folded_model;
        // A failover leg may follow a long first one; the key may have been evicted and saved meanwhile, and
        // `build` reads the map alone.
        if let Some(key) = memory_key {
            self.memory.restore(key, (self.clock)()).await;
        }
        // A credit token is good on the organization that issued it alone. It stays on a request to the account that
        // issued it, under the incarnation that issued it, whatever the router holds for that account. On each other
        // request it stays only where both organizations are known and equal. Where an issuer was replaced under its
        // id, the id names another account now. A served account that the registry replaced since its credential was
        // read names no organization. The four reads take one snapshot, so a reload between them cannot pair two
        // registries.
        let cut_credit_token = admitted.credit_token_member && {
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
        };
        // The body for this leg and what the editor added to it; the head is built per pass and reports its own.
        let build = |skip: &BTreeSet<Injected>| -> Built {
            let mut edited = admitted.raw.to_vec();
            let mut body_injected = Vec::new();
            let mut inject_betas: Vec<Injected> = Vec::new();
            let writes_cost_money =
                pays_for_writes(account.kind, usage_based, selection.in_overage);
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
            let claims_its_ttl =
                |edits: &BodyEdits| edits.cache_ttl_marked || edits.cache_ttl_edited;
            // Isolated per account, so a failover never carries one account's previous request id, or the
            // previous message id a diagnostics member names, into another account's memory.
            let previous = memory_key
                .map(|key| self.memory.previous(key, &account.id, folded_model))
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
                self.router.predecessor(&PredecessorQuery {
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
                    sign_placeholder: self.sign_cch_placeholder,
                    detach_diagnostics: detach,
                },
            )?;
            if edits.diagnostics_detached {
                tracing::debug!(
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
        };
        // Seeded from what this account has already refused, so a leg the operator has not touched since the
        // last 400 never resubmits a field or a beta the upstream is known to reject.
        let mut skip: BTreeSet<Injected> = self.memory.refused(account);
        let mut built = match build(&skip) {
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
                &credential.kind,
                authority,
                wire_body.len(),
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
                && phoebis_cch::string_member_span(
                    &built.body,
                    &["diagnostics", "previous_message_id"],
                )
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
                diagnostics,
                diagnostics_named,
                end_guard: &mut *end_guard,
                fresh_pin: selection.pin.is_some() && !selection.trace.renewed,
                funding_ordinal,
                head: &mut leg_head,
                injected: &injected,
                pin_epoch,
                replayed,
                selection,
                seq,
                stripped: &stripped,
                thinking_diagnostics,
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
                    tracing::warn!(host = %authority, "the upstream host does not resolve");
                    Next::FailOver { auth_marked: false }
                }
                Err(failure) => {
                    let written = matches!(failure, AttemptFailure::Lost(_));
                    tracing::warn!(account = %account.id, %failure, "the upstream did not answer");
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
                    match build(&skip) {
                        Ok(rebuilt) => {
                            wire_body = on_the_wire(&rebuilt.body);
                            built = rebuilt;
                        }
                        Err(error) => {
                            tracing::error!(account = %account.id, %error, "a strip retry could not rebuild the body it just stripped from");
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

/// What the same-account leg reads about the request it is part of: fixed at admission and shared by every
/// account the request tries.
struct Admitted<'a> {
    /// The request's class is auxiliary (a class header outside the refreshing classes).
    auxiliary: bool,
    /// The pool's own policy, off by default; read once at admission since a migrated attempt still prices the
    /// same request against the same policy, only the account's overage state changes per destination.
    cache_ttl_policy: CacheTtlPolicy,
    caller: &'a HeaderMap,
    /// The two boundary chains the client's body hashed, for the affinity report.
    chains: &'a Chains,
    /// The request's class, read once at admission and carried to every leg's renewal, which reads from it what the
    /// answer's end ended.
    class: TurnClass,
    /// The request is the client's own auto-mode classifier call (`ClientFacts.classifier`), read once at admission
    /// and shared by every leg: its selection carries the flag, and its usage reports carry the selection's judged
    /// value, whose charge reads `On` where the leg's account is the judged turn's.
    classifier: bool,
    /// The client's body carries its own top-level `diagnostics` member, which the edit never rewrites.
    client_diagnostics: bool,
    /// The client sent its body gzip, which `upstream_gzip: auto` mirrors toward the upstream.
    client_gzip: bool,
    /// The client stamped a hash the drift check verified, which every leg re-signs (`NativeEdit::client_hash`).
    client_hash: bool,
    client_version: Option<String>,
    /// The client's body carries a top-level `fallback_credit_token`. The leg's cut walks the body only then, so a body
    /// without the member skips the cut's walks and the snapshot it reads.
    credit_token_member: bool,
    /// The relay's clock past which the attempt loop answers the exhaustion rather than selecting again, and at
    /// which a wait on an account's backoff ends: admission plus `head_timeout` less `ATTEMPT_DEADLINE_MARGIN`.
    /// `None` when `head_timeout` is no longer than the margin.
    deadline: Option<i64>,
    /// Whether the relay inserts the `diagnostics` member and its beta, resolved at admission: the pool's
    /// `cache_diagnostics` switch is on, the request is not a `count_tokens` request, and the client's body carries
    /// a cache marker of its own and a tools list of one or more. A count never gets either, since the public
    /// schema refuses an unknown top-level member and the beta names nothing there, and a 400 on that path must
    /// never latch the account for its inference requests.
    diagnostics: bool,
    fallback_ms: i64,
    /// The request carried `speed: "fast"`: fast eligibility applies to its selections and its throttles cool the
    /// fast lane.
    fast: bool,
    /// Whether this request already waited out the token endpoint's floor on some account. Set through the shared
    /// reference, so no leg needs a parameter for it; atomic because `Admitted` is borrowed across the handler's
    /// awaits and that future has to be `Send`.
    floor_held: AtomicBool,
    identity: &'a RequestIdentity,
    key: &'a ApiKeyRow,
    /// The cache lane the request writes to, composed once at admission since no failover changes the body.
    lane: String,
    /// The selection's `marker` fact, which the request's row keeps as well.
    marker: bool,
    /// What every build does with a body that carries no marker. The cache TTL policy's `inject_when_absent` choice
    /// leaves an auxiliary body as sent, since a one-off helper's write is a write nothing reads, and the `marker`
    /// fact reads this choice, so the cache gate never counts on a member the body will not get.
    markerless: Markerless,
    /// The largest TTL of the client's own cache markers, the renewal's TTL when no rewrite applied.
    markers_ttl_ms: Option<i64>,
    /// The session memory key this request reads under, absent when the request carries no session. The key is an
    /// inference's alone, so a probe reads nothing under it, and its answer is never remembered, since the id that the
    /// probe was given belongs to the turn it replayed.
    memory_key: Option<MemoryKey>,
    /// Whether a failover report hands this request's pin on: a portable request's, never a probe's, which never moves
    /// the pin it warms. A probe's next selection reads the cooldown or the mark on the pinned member and answers it.
    moves_pins: bool,
    /// The caller's head as it arrived, absent for an in-process caller and for a connection the recorder
    /// gave up on.
    original: Option<&'a OriginalHead>,
    /// The pool the key was in at admission, whose policy this request was admitted under; `None` for a key whose
    /// pool the snapshot did not hold.
    pool_id: Option<String>,
    portability: Portability,
    raw: &'a Bytes,
    /// The first-party fields to restore, absent for anything but a `claude-cli/` inference request or a probe of one.
    restore: Option<RestoreContext>,
    /// The pool's `retry_in_place_seconds`: the longest throttle waited out on the same account, and the
    /// longest a held selection waits for a slot.
    retry_in_place: Duration,
    target: &'a str,
    /// Whether a leg asks for the thinking-binding beta, resolved at admission: the pool's `thinking_diagnostics`
    /// switch is on, the request is not a `count_tokens` request, and the body's `thinking.type` is a string other
    /// than `disabled`.
    thinking_diagnostics: bool,
    trace: &'a Trace,
    /// The bound a reset wait and the slow-down and rewrite holds sleep under: `deadline` where the head timeout leaves
    /// one, else the head timeout itself, so a short head timeout bounds the waits that would otherwise outlast it.
    wait_bound: i64,
}

impl Admitted<'_> {
    /// The outcome of this request on `account_id`, naming the trace, key, identity and client version it was
    /// admitted with.
    fn outcome(
        &self,
        account_id: &str,
        upstream_status: u16,
        attempt: u8,
        written: bool,
        pin_epoch: Option<u64>,
        cache_ttl_ms: Option<i64>,
    ) -> RelayOutcome {
        relay_outcome(
            self.trace,
            Some(self.key),
            Some(self.identity),
            account_id,
            upstream_status,
            attempt,
            written,
            self.client_version.clone(),
            pin_epoch,
            cache_ttl_ms,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn relay_outcome(
    trace: &Trace,
    key: Option<&ApiKeyRow>,
    identity: Option<&RequestIdentity>,
    account_id: &str,
    upstream_status: u16,
    attempt: u8,
    written: bool,
    client_version: Option<String>,
    pin_epoch: Option<u64>,
    cache_ttl_ms: Option<i64>,
) -> RelayOutcome {
    RelayOutcome {
        request_id: trace.request_id.clone(),
        key_id: key.map(|k| k.id.clone()),
        pool_id: key.map(|k| k.pool_id.clone()),
        // Matches `RequestObserved.session_id`: the client's own session.
        session_id: identity.and_then(|i| i.session_id.clone()),
        canonical_model: identity.map(|i| i.canonical_model.clone()),
        account_id: account_id.to_string(),
        upstream_status,
        attempt,
        written,
        client_drift: None,
        client_contract: None,
        client_version,
        error_code: None,
        class: None,
        pin_epoch,
        received_at: trace.received_at,
        head_at: None,
        upstream_request_id: None,
        cache_ttl_ms,
        overage_in_use: None,
        account_kind: None,
        usage_based: false,
        diagnostics: None,
        diagnostics_named: false,
        thinking_diagnostics: None,
        obstacle: None,
        held: trace.held(),
        judged: None,
    }
}

/// What one selected account produced: an answer for the caller; nothing, in which case the loop selects the
/// next account; or the end of the wire-submission index, which the loop answers as the pool's untimed
/// exhaustion. The account is already in `attempted` in every case.
enum Leg {
    AtCap,
    /// `auth_marked` is whether the leg marked its account `reauth_required`.
    FailOver {
        auth_marked: bool,
    },
    Respond(Response),
}

/// The caller's own `User-Agent`, the only handle an operator has on which client drifted. The answer is `Debug`
/// alone, so a log line can write it only with `?`: a caller can send ` key=other` in it, and an unquoted value would
/// read as a field of the line.
fn user_agent(headers: &HeaderMap) -> impl std::fmt::Debug + '_ {
    crate::identity::user_agent_of(headers).map_or("", phoebis_bus::user_agent_cut)
}

/// Local identifier for one relayed request, echoed in every local error body so a caller's failure can be
/// tied to the log line that explains it.
pub fn new_request_id() -> String {
    format!("req_phoebis_{:032x}", rand::random::<u128>())
}

fn with_outcome(mut response: Response, outcome: RelayOutcome) -> Response {
    response.extensions_mut().insert(outcome);
    response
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
