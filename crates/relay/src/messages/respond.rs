//! The half of an attempt that runs once the upstream's head is in.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::response::Response;
use bytes::Bytes;
use futures::future::BoxFuture;
use phoebis_bus::{AttemptOutcome, DiagnosticsSource, Kind};
use phoebis_oauth::AcquireError;
use phoebis_routing::{
    AccountTicket, AffinityReport, Exhaustion, Generations, JudgedCharge, Report, Selection,
};
use phoebis_store::{AccountRow, AccountState, StateCause};
use phoebis_transport::decode::{decoder, encoding, Encoding};
use phoebis_transport::pool::Conn;
use phoebis_transport::response::{framing, keep_alive, BodyReader, ResponseHead};
use phoebis_transport::TransportError;
use tokio_util::sync::CancellationToken;

use super::attempts::Waited;
use super::credential::Credential;
use super::forward::{is_event_stream, Forward};
use super::guards::{ending, EndGuard, Guards, HeadGuard, EXHAUSTED, TRANSPORT_ERROR};
use super::reports::{cooldown_set, failover_reports};
use super::trace::Trace;
use super::{Admitted, ProbeObstacle, Relay, RelayOutcome, LOG_TARGET};
use crate::body::marker_ttls;
use crate::classify::{
    classify, error_message, is_rate_limit_event, refused_injected, Cooldown, HeadContext, Verdict,
};
use crate::dispatch::{until_canceled, Sent};
use crate::errors::{FailureClass, ACCOUNT_CANCELED};
use crate::exhaustion::exhaustion_failure;
use crate::hold::{hold, Commit, Held, Inspect};
use crate::memory::{Injected, MemoryHolder};
use crate::ratelimit::{retry_after, HeadReading};
use crate::stream::{
    drain_bounded, AffinityFacts, Checkin, Drained, OnError, OnMessageId, OnWhole, Renewal,
    TurnClass, Waiting, MAX_BUFFERED_BODY,
};
use crate::CacheTtl;

/// The TTL a renewal names when neither a rewrite nor a marker of the client's own says one.
const DEFAULT_CACHE_TTL_MS: i64 = CacheTtl::FiveMinutes.ms();

/// Bytes fed to a decoder at a time, so `MAX_BUFFERED_BODY` is checked as the copy grows rather than after a
/// small compressed body has already expanded into memory.
const DECODE_PIECE: usize = 4096;

impl Relay {
    /// The half of an attempt that runs once the head is in: the drain, the pre-commit hold, the verdict, and
    /// the response or the decision to move on.
    pub(super) async fn respond(
        &self,
        mut ctx: Responding<'_>,
        sent: Sent<Conn>,
        checkin: Checkin,
    ) -> Next {
        let Sent {
            conn,
            head,
            leftover,
            written_at,
        } = sent;
        // Shared with the post-commit error hook, which outlives this call on the body task.
        let head = Arc::new(head);
        let (head_at, reading, outcome) = self.read_head(&ctx, &head).await;
        // An answer that frames no body pools nothing: the return drops its connection with the unread bytes.
        let framing = match framing(&head) {
            Ok(framing) => framing,
            Err(error) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    account = %ctx.account.id,
                    request_id = %ctx.admitted.trace.request_id,
                    %error,
                    "the answer's length lines frame no body",
                );
                return self
                    .unread(&mut ctx, &head, written_at, Unread::Failed(error), outcome)
                    .await;
            }
        };
        let reusable = keep_alive(&head, &framing);
        let kept = reusable.then_some(checkin);
        let mut reader = BodyReader::new(conn, leftover, framing);

        let drained = match self.drain(&ctx, &head, &mut reader).await {
            Ok(drained) => drained,
            Err(unread) => {
                return self
                    .unread(&mut ctx, &head, written_at, unread, outcome)
                    .await;
            }
        };
        // A body drained whole hands its connection back to the pool where it ended with no byte behind it and the
        // head lets the connection be kept.
        let (buffered, mut reader, cut) = match drained {
            Some(Drained::Complete(buffered)) => {
                if let Some(checkin) = &kept {
                    checkin.clone().put(reader);
                }
                (Some(buffered), None, false)
            }
            Some(Drained::TooLarge(prefix)) => (Some(prefix), Some(reader), true),
            None => (None, Some(reader), false),
        };
        // Decoded once: the classification reads the text, and a body drained whole is forwarded as it decoded.
        let decoded = buffered.as_ref().map(|b| decode_drained(&head, b, cut));
        let text = decoded.as_ref().and_then(|d| d.as_deref().ok());
        let held = match self.hold_stream(&ctx, &head, reader.as_mut()).await {
            Ok(held) => held,
            Err(unread) => {
                return self
                    .unread(&mut ctx, &head, written_at, unread, outcome)
                    .await;
            }
        };
        let commit = held.as_ref().map(|h| &h.commit);
        let first_event = match commit {
            Some(Commit::Error(data)) => Some(data),
            _ => None,
        };
        // Read once for the verdict, for the attempt's recorded outcome and for the rate-limit families a
        // committed error keeps.
        let rate_limit_event = first_event.is_some_and(|data| is_rate_limit_event(data));
        let Judged {
            arrived,
            auth_failed,
            verdict,
        } = self
            .judge(
                &mut ctx,
                HeadRead {
                    commit,
                    cut,
                    head: &head,
                    head_at,
                    rate_limit_event,
                    reading: &reading,
                    text,
                    written_at,
                },
            )
            .await;

        let (cooldown, mark, moves_pin) = match verdict {
            // A rejected replay is conclusive: the refreshed token was refused too. The cache refuses that token's
            // lineage at once, so no leg dials it again while the report below reaches the snapshot.
            Verdict::Refresh if ctx.replayed => {
                self.manager
                    .refuse_rejected(ctx.account, ctx.credential_generation)
                    .await;
                (
                    None,
                    Some((AccountState::ReauthRequired, StateCause::AuthFailed)),
                    false,
                )
            }
            Verdict::Refresh => {
                // Nothing of the rejection goes back, so a body cut at the bound gives up its connection before
                // the ladder's waits rather than hold the rest unread through them.
                drop(reader.take());
                match self.climb_ladder(&ctx).await {
                    Ladder::Refreshed(credential) => return Next::Replay(credential),
                    Ladder::Ended { mark, moves_pin } => (None, mark, moves_pin),
                    // The 401's head is this attempt's, published before the verdict.
                    Ladder::Canceled => {
                        ctx.answers();
                        return Next::Respond(self.canceled_after_head(&ctx, head.status).await);
                    }
                }
            }
            // `classify` only returns this under `can_strip`, so the one-round rule is already applied; without
            // it the same 400 classifies as `Commit` and is forwarded as any other.
            Verdict::StripInjected(items) => {
                return Next::Strip(items);
            }
            // An account marked for re-authentication keeps its pin, as a refresh's own mark does: the next
            // selection moves the session off it under the account's state.
            Verdict::FailOver { cooldown, mark } => (
                cooldown,
                mark,
                mark.map(|(state, _)| state) != Some(AccountState::ReauthRequired),
            ),
            Verdict::Commit => {
                ctx.answers();
                self.commit_reports(&ctx, &head, first_event.is_some())
                    .await;
                // Sent where the answer ends, the only place its usage is known.
                let renewal = self.renewal(&ctx);
                let responded = match (decoded, reader) {
                    (Some(decoded), None) => {
                        let guards = ctx.guards();
                        self.forward_buffered(
                            ctx.admitted.trace,
                            &head,
                            decoded,
                            outcome,
                            renewal,
                            guards,
                        )
                        .await
                    }
                    // A body cut at the bound goes out from the prefix the drain read, a held stream from its held
                    // bytes, and the reader produces the rest.
                    (_, reader) => {
                        let affinity = (head.status == 200).then(|| self.affinity(&ctx)).flatten();
                        let on_message_id = self.message_id_hook(&ctx);
                        let on_whole = self.whole_answer_hook(&ctx, &head);
                        let (prefix, held, on_error) = match held {
                            None => (Bytes::new(), None, None),
                            Some(Held { bytes, inspect, .. }) => {
                                let on_error = self.error_hook(&ctx, &head, reading);
                                (bytes, Some(inspect), Some(on_error))
                            }
                        };
                        let guards = ctx.guards();
                        self.stream(Forward {
                            affinity,
                            cancel: ctx.cancel.clone(),
                            checkin: kept,
                            guards,
                            head: &head,
                            held,
                            incarnation: ctx.account.incarnation,
                            on_error,
                            on_message_id,
                            on_whole,
                            outcome,
                            prefix: buffered.unwrap_or(prefix),
                            rate_limit_event: false,
                            reader: reader.expect(
                                "a head the table reads no body for, or one cut at the bound, still holds its reader",
                            ),
                            renewal,
                            trace: ctx.admitted.trace,
                        })
                        .await
                    }
                };
                return Next::Respond(responded);
            }
        };
        let auth_marked = mark.map(|(state, _)| state) == Some(AccountState::ReauthRequired);
        let retry_in_place = self
            .report_failover(
                &ctx,
                FailOver {
                    arrived,
                    cooldown,
                    head: &head,
                    mark,
                    moves_pin,
                    rate_limit_event,
                    reading: &reading,
                    text,
                },
            )
            .await;
        if let Some(delay) = retry_in_place {
            drop(reader);
            return Next::RetryInPlace(delay);
        }
        // A held stream cannot be rewound onto another connection, so the only way not to commit it is to drop
        // it unread; a request bound to its account takes it as it came.
        if let Some(held) = held {
            if ctx.admitted.portability.is_portable() {
                drop(reader);
                return Next::FailOver { auth_marked };
            }
            ctx.answers();
            let guards = ctx.guards();
            return Next::Respond(
                self.stream(Forward {
                    affinity: None,
                    cancel: ctx.cancel.clone(),
                    checkin: None,
                    guards,
                    head: &head,
                    held: Some(held.inspect),
                    incarnation: ctx.account.incarnation,
                    on_error: None,
                    on_message_id: None,
                    on_whole: None,
                    outcome,
                    prefix: held.bytes,
                    rate_limit_event,
                    reader: reader
                        .expect("a streaming head still holds the reader the hold read from"),
                    renewal: None,
                    trace: ctx.admitted.trace,
                })
                .await,
            );
        }
        if ctx.admitted.portability.is_portable() {
            return Next::FailOver { auth_marked };
        }
        // A request bound to its account takes every head from here as its answer.
        ctx.answers();
        if auth_failed {
            // A non-portable request keeps its account, so its authentication failure is the last word here.
            let release = moves_pin
                .then(|| self.release_on(&ctx, head.status))
                .flatten();
            return Next::Respond(
                self.authentication_exhausted(&mut ctx, outcome, release, auth_marked)
                    .await,
            );
        }
        let Some(reader) = reader else {
            let guards = ctx.guards();
            return Next::Respond(
                self.forward_buffered(
                    ctx.admitted.trace,
                    &head,
                    decoded.expect("a head whose reader is gone was drained whole"),
                    outcome,
                    None,
                    guards,
                )
                .await,
            );
        };
        // A body cut at the bound: the prefix the drain read, then the rest.
        let guards = ctx.guards();
        Next::Respond(
            self.stream(Forward {
                affinity: None,
                cancel: ctx.cancel.clone(),
                checkin: kept,
                guards,
                head: &head,
                held: None,
                incarnation: ctx.account.incarnation,
                on_error: None,
                on_message_id: None,
                on_whole: None,
                outcome,
                prefix: buffered.unwrap_or_default(),
                rate_limit_event: false,
                reader,
                renewal: None,
                trace: ctx.admitted.trace,
            })
            .await,
        )
    }

    /// The head's reading and outcome with the instant of its arrival, its three reports sent.
    async fn read_head(
        &self,
        ctx: &Responding<'_>,
        head: &ResponseHead,
    ) -> (i64, HeadReading, RelayOutcome) {
        // When the head arrived, which is what stamps the overage evidence below for an upstream that
        // sends no `Date` of its own.
        let head_at = (self.clock)();
        let reading = HeadReading::parse(head);
        let observed_at = reading.date.unwrap_or(head_at);
        let mut outcome = ctx.outcome(head.status);
        outcome.head_at = Some(head_at);
        outcome.upstream_request_id = head.get("request-id").map(str::to_string);
        outcome.overage_in_use = reading.unified.as_ref().and_then(|u| u.overage_in_use);
        self.report_overage(ctx.account, reading.unified.as_ref(), observed_at)
            .await;
        self.report_head_sample(
            ctx.account,
            head,
            &reading,
            &ctx.admitted.identity.canonical_model,
            observed_at,
            &ctx.admitted.trace.request_id,
        )
        .await;
        self.report_organization(ctx.account, head).await;
        (head_at, reading, outcome)
    }

    /// The body of a head that the table reads one for, `None` for each other head.
    async fn drain(
        &self,
        ctx: &Responding<'_>,
        head: &ResponseHead,
        reader: &mut BodyReader<Conn>,
    ) -> Result<Option<Drained>, Unread> {
        // The drain stops at a bound. A body past it is classified from the prefix the drain read as if it were the
        // whole body, and keeps its reader for the rest should the verdict forward it.
        if !matches!(head.status, 400 | 401 | 403 | 404 | 429) {
            return Ok(None);
        }
        let Some(drained) =
            until_canceled(drain_bounded(reader, self.limits.idle_timeout), ctx.cancel).await
        else {
            return Err(Unread::Canceled);
        };
        match drained {
            Ok(drained) => Ok(Some(drained)),
            Err(error) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    account = %ctx.account.id,
                    request_id = %ctx.admitted.trace.request_id,
                    %error,
                    "the rejection body was not readable",
                );
                Err(Unread::Failed(error))
            }
        }
    }

    /// A streaming 200 held until it commits, `None` for each other answer.
    async fn hold_stream(
        &self,
        ctx: &Responding<'_>,
        head: &ResponseHead,
        reader: Option<&mut BodyReader<Conn>>,
    ) -> Result<Option<Held>, Unread> {
        // An error event ahead of `message_start` is a rejection the caller must never see, because the request can
        // still go to another account.
        let streaming = head.status == 200 && is_event_stream(head);
        let (true, Some(reader)) = (streaming, reader) else {
            return Ok(None);
        };
        let inspect = Inspect::new(match encoding(head) {
            Ok(Encoding::Identity) => None,
            Ok(coding) => Some(self.copy_decoder(coding)),
            Err(_) => None,
        });
        let Some(result) =
            until_canceled(hold(reader, inspect, self.limits.hold_timeout), ctx.cancel).await
        else {
            return Err(Unread::Canceled);
        };
        match result {
            Ok(held) => Ok(Some(held)),
            Err(error) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    account = %ctx.account.id,
                    request_id = %ctx.admitted.trace.request_id,
                    %error,
                    "the stream ended before it committed",
                );
                Err(Unread::Failed(error))
            }
        }
    }

    async fn judge(&self, ctx: &mut Responding<'_>, read: HeadRead<'_>) -> Judged {
        let HeadRead {
            commit,
            cut,
            head,
            head_at,
            rate_limit_event,
            reading,
            text,
            written_at,
        } = read;
        // The commit's own arrival time: a held stream may have taken most of the hold timeout to commit.
        let arrived = (self.clock)();
        // A stream that commits on `message_start` is the leg's final answer: the upstream writes the cache from here.
        if let (Some(leg_head), Some(Commit::MessageStart(_))) = (ctx.head.as_mut(), commit) {
            leg_head.arrived(arrived);
        }
        // A second refusal of an item the leg no longer sends quotes the request's own text and says nothing of the
        // account. A 400 whose text was not read whole can be that refusal.
        let unread = head.status == 400 && (cut || text.is_none());
        if latches(ctx.admitted.trace) && !unread {
            let refused = refused_injected(head.status, text, ctx.stripped);
            for item in ctx.stripped.iter().filter(|item| !refused.contains(item)) {
                self.memory.latch(ctx.account, *item);
            }
        }
        let verdict = classify(
            head,
            &HeadContext {
                kind: ctx.account.kind,
                canonical_model: &ctx.admitted.identity.canonical_model,
                now: arrived,
                fallback_ms: ctx.admitted.fallback_ms,
                rate_limit_event,
                body_prefix: text,
                injected: ctx.injected,
                can_strip: ctx.stripped.is_empty(),
                wire_model: &ctx.admitted.identity.folded_model,
                model_rejection_ms: phoebis_routing::saturating_ms(self.limits.model_rejection),
                fast: ctx.admitted.fast,
                reading,
                shared_windows: ctx.selection.shared_windows,
            },
        );
        let committing = match commit {
            Some(Commit::MessageStart(data) | Commit::Error(data)) => Some(data.clone()),
            _ => None,
        };
        let cooldown_seen = match &verdict {
            Verdict::FailOver { cooldown, .. } => cooldown.as_ref(),
            _ => None,
        };
        let auth_failed = matches!(
            verdict,
            Verdict::Refresh
                | Verdict::FailOver {
                    mark: Some((AccountState::ReauthRequired, _)),
                    ..
                }
        );
        let classified = attempt_outcome(&verdict, head.status, rate_limit_event);
        ctx.admitted
            .trace
            .head(
                ctx.attempt,
                head,
                committing,
                classified,
                cooldown_set(cooldown_seen, &ctx.admitted.identity.canonical_model),
                written_at,
                head_at,
            )
            .await;
        Judged {
            arrived,
            auth_failed,
            verdict,
        }
    }

    async fn unread(
        &self,
        ctx: &mut Responding<'_>,
        head: &ResponseHead,
        written_at: i64,
        unread: Unread,
        outcome: RelayOutcome,
    ) -> Next {
        Next::Respond(match unread {
            Unread::Canceled => self.canceled(ctx, head, written_at).await,
            Unread::Failed(error) => {
                ctx.ending(TRANSPORT_ERROR);
                ctx.answers();
                self.unreadable(ctx.admitted.trace, &error, outcome).await
            }
        })
    }

    /// Refreshes the rejected token in up to two tries, with at most one wait between them.
    async fn climb_ladder(&self, ctx: &Responding<'_>) -> Ladder {
        let mut tries = 0u8;
        loop {
            tries += 1;
            match self
                .manager
                .refresh_now(ctx.account, ctx.credential_generation)
                .await
            {
                Ok(token) => return Ladder::Refreshed(Credential::from(token)),
                // A 401 that an earlier sign-in earned says nothing of the account's current sign-in, so the
                // leg waits for nothing and reports nothing, and the request fails over as it does for a stale
                // credential.
                Err(AcquireError::Stale) => {
                    return Ladder::Ended {
                        mark: None,
                        moves_pin: false,
                    }
                }
                // Once the ladder ends nothing was replaced, so the account is finished for this request
                // and nothing of the upstream's 401 goes back: the request fails over, and a request with
                // no account left, or one bound to this account, is answered the router's own exhaustion.
                // An account the refresh found marked, by its own invalid_grant or by a disconnect
                // meanwhile, keeps its pin for the next selection to end under the account's state; any
                // other failure moves the pin.
                Err(error) => {
                    tracing::warn!(
                        target: LOG_TARGET,
                        account = %ctx.account.id,
                        request_id = %ctx.admitted.trace.request_id,
                        %error,
                        "the rejected token could not be refreshed",
                    );
                    let marked = matches!(
                        error,
                        AcquireError::Disconnected
                            | AcquireError::ReauthRequired(..)
                            | AcquireError::Unpaired
                    );
                    if marked || tries == 2 {
                        // A disconnect reached the registry through the admin's own reload; the
                        // re-authentication mark is the manager's store write alone, so it is reported:
                        // the routing writer's fenced write and the reload after it take the snapshot's
                        // row off `ready`, and until that reload the manager's cache refuses the marked
                        // credential, so no leg dials the account in between. The word is the manager's,
                        // so the re-report stores what its own write stored.
                        let mark = matches!(error, AcquireError::ReauthRequired(..))
                            .then_some((AccountState::ReauthRequired, StateCause::RefreshFailed));
                        return Ladder::Ended {
                            mark,
                            moves_pin: !marked,
                        };
                    }
                    // One wait on the same account, bounded by the manager's own rule: a short refusal
                    // clears in seconds and a token endpoint's bad minute in a minute, both cheaper than
                    // moving a warm session; a backoff asked for past the floor is not waited out, and
                    // the minute is waited out once per request, since a second account's bad minute is
                    // the same minute. The armed length tells the two apart, not the time left, which a
                    // clock that moved since the arming would misread.
                    let Some(backoff) = self.manager.backoff(&ctx.account.id) else {
                        return Ladder::Ended {
                            mark: None,
                            moves_pin: true,
                        };
                    };
                    let floor = backoff.length_ms > phoebis_oauth::TRANSIENT_BACKOFF_MS;
                    if backoff.length_ms > phoebis_oauth::SERVER_ERROR_BACKOFF_MS
                        || (floor && ctx.admitted.floor_held.load(Ordering::Relaxed))
                    {
                        return Ladder::Ended {
                            mark: None,
                            moves_pin: true,
                        };
                    }
                    if floor {
                        ctx.admitted.floor_held.store(true, Ordering::Relaxed);
                    }
                    match self
                        .wait_out(backoff.until, ctx.admitted.deadline, ctx.cancel, None)
                        .await
                    {
                        Waited::Cleared | Waited::Head => {}
                        // The attempt loop answers the exhaustion past the deadline; this account is done.
                        Waited::Deadline => {
                            return Ladder::Ended {
                                mark: None,
                                moves_pin: true,
                            }
                        }
                        Waited::Canceled => return Ladder::Canceled,
                    }
                }
            }
        }
    }

    /// The funding retry's report. `errored` is whether the held stream committed on an error event.
    async fn commit_reports(&self, ctx: &Responding<'_>, head: &ResponseHead, errored: bool) {
        // A message request's success on a `funding_required` account is the retry that clears its mark. A
        // token count is admitted under the same rule, but a counting answer says nothing about the
        // balance, and neither does an error event the held stream committed on.
        if ctx.account.state == AccountState::FundingRequired
            && ctx.admitted.trace.kind != Kind::CountTokens
            && (200..300).contains(&head.status)
            && !errored
        {
            self.router
                .report(Report::AccountState {
                    account_id: ctx.account.id.clone(),
                    state: AccountState::Ready,
                    generations: ctx.generations(),
                    cause: StateCause::FundingRetry,
                    detail: None,
                    dispatched_ordinal: ctx.funding_ordinal,
                })
                .await;
        }
    }

    /// The hook that remembers the answer's message id, for a request that carried or received the member.
    fn message_id_hook(&self, ctx: &Responding<'_>) -> Option<OnMessageId> {
        // An answer is remembered only for a request that carried or received the member, so a helper the gate
        // refused never becomes the next turn's named predecessor.
        ctx.admitted
            .memory_key
            .as_ref()
            .filter(|_| ctx.diagnostics.is_some())
            .map(|key| {
                let memory = self.memory.clone();
                let key = key.clone();
                let account_id = ctx.account.id.clone();
                let holder = ctx.holder;
                // The same wire-spelling key that `LegBuild::build` reads `previous` under, not the resolved identity.
                let model = ctx.admitted.identity.folded_model.clone();
                let clock = self.clock.clone();
                Box::new(move |id: String| {
                    // Awaited on the body task before the next piece goes out, so the caller's next
                    // request finds the id in memory and a shutdown flush carries it; the restore is
                    // a store read only on a miss. Stamped at fire time, so a slow body never moves
                    // `last_seen` back to the head's clock.
                    Box::pin(async move {
                        let now = (clock)();
                        memory
                            .record_message_id(&key, &account_id, holder, &model, &id, now)
                            .await;
                    }) as BoxFuture<'static, ()>
                }) as OnMessageId
            })
    }

    /// The hook that writes the session memory's previous request id, `None` where the answer leaves it as it is. An
    /// answer that ends short joins no transcript, so the write waits for the whole answer.
    fn whole_answer_hook(&self, ctx: &Responding<'_>, head: &ResponseHead) -> Option<OnWhole> {
        let key = ctx.admitted.memory_key.clone()?;
        let request_id = match ctx.admitted.class {
            // A compaction's summary takes the transcript's place, so no answer stands ahead of the next turn.
            TurnClass::Compaction => None,
            // The client's own builder names the last whole answer of its transcript, which only a conversation turn's
            // answer joins.
            TurnClass::Main | TurnClass::Subagent | TurnClass::Workflow => {
                Some(head.get("request-id")?.to_string())
            }
            TurnClass::Other => return None,
        };
        let memory = self.memory.clone();
        let account_id = ctx.account.id.clone();
        let holder = ctx.holder;
        let clock = self.clock.clone();
        Some(Box::new(move || {
            Box::pin(async move {
                // Stamped at fire time, as the message id's hook is.
                let now = (clock)();
                memory
                    .set_request_id(&key, &account_id, holder, request_id.as_deref(), now)
                    .await;
            })
        }))
    }

    /// The hook that records a rate-limit error behind the commit.
    fn error_hook(
        &self,
        ctx: &Responding<'_>,
        head: &Arc<ResponseHead>,
        reading: HeadReading,
    ) -> OnError {
        let fallback_ms = ctx.admitted.fallback_ms;
        let model_rejection_ms = phoebis_routing::saturating_ms(self.limits.model_rejection);
        let fast = ctx.admitted.fast;
        let shared_windows = ctx.selection.shared_windows;
        let generations = ctx.generations();
        // Two spellings captured for two purposes that diverge once a resolution lands: the
        // canonical id is the cooldown's scope and the failover reports' model, the folded
        // spelling is the wire model `classify`'s rejection arm matches the upstream's own
        // words against.
        let (router, clock, account_id, kind, canonical_model, wire_model, pin, request_id) = (
            self.router.clone(),
            self.clock.clone(),
            ctx.account.id.clone(),
            ctx.account.kind,
            ctx.admitted.identity.canonical_model.clone(),
            ctx.admitted.identity.folded_model.clone(),
            ctx.admitted
                .moves_pins
                .then(|| ctx.selection.pin.clone())
                .flatten(),
            ctx.admitted.trace.request_id.clone(),
        );
        let head = Arc::clone(head);
        Box::new(move |data: Bytes, waiting: &mut Waiting| {
            // After commit nothing fails over. A rate-limit error records the cooldown
            // and, on a portable request, invalidates the pin so the next request
            // migrates. A non-portable request keeps its pin. The deadline is measured
            // from the error's arrival, not from the selection.
            let now = clock();
            let verdict = classify(
                &head,
                &HeadContext {
                    kind,
                    canonical_model: &canonical_model,
                    now,
                    fallback_ms,
                    rate_limit_event: is_rate_limit_event(&data),
                    body_prefix: None,
                    // Nothing is stripped after a commit: this observer only records a
                    // rate-limit cooldown, and a 400 (which alone can name an injected item)
                    // never reaches it.
                    injected: &[],
                    can_strip: false,
                    wire_model: &wire_model,
                    model_rejection_ms,
                    fast,
                    reading: &reading,
                    shared_windows,
                },
            );
            if let Verdict::FailOver { cooldown, mark } = verdict {
                for report in failover_reports(
                    &account_id,
                    &canonical_model,
                    cooldown,
                    // The head of a committed stream is its 200 head, from before the refusal, so it
                    // names no share of the refusal.
                    None,
                    mark.map(|(state, cause)| (state, cause, None)),
                    pin,
                    &request_id,
                    generations,
                    now,
                ) {
                    waiting.send(&router, report);
                }
            }
        })
    }

    /// Reports the failover, and answers how long the leg waits where it tries the same account again.
    async fn report_failover(
        &self,
        ctx: &Responding<'_>,
        failing: FailOver<'_>,
    ) -> Option<Duration> {
        let FailOver {
            arrived,
            cooldown,
            head,
            mark,
            moves_pin,
            rate_limit_event,
            reading,
            text,
        } = failing;
        // A mark this head forms carries the upstream's own words for it to the log's row.
        let marked = |(state, cause): (AccountState, StateCause)| {
            (state, cause, text.and_then(error_message))
        };
        let retry_in_place = self.retry_in_place(
            ctx,
            head,
            reading.date,
            cooldown.as_ref(),
            mark.map(|(state, _)| state),
            arrived,
        );
        // A non-portable request keeps its pin: the answer goes back to the client on the account that holds
        // its state, and only the cooldown is recorded. So does one about to retry in place: the row is there
        // for the siblings, and the pin stays where the retry lands.
        let hands_pin = ctx.admitted.moves_pins && moves_pin && retry_in_place.is_none();
        for report in failover_reports(
            &ctx.account.id,
            &ctx.admitted.identity.canonical_model,
            cooldown,
            // The head of a held stream whose first event is the rate limit is its 200 head, from before the refusal,
            // so it names no share of the refusal.
            reading
                .unified
                .as_ref()
                .and_then(|u| u.overage_utilization)
                .filter(|_| !rate_limit_event),
            mark.map(marked),
            hands_pin.then(|| ctx.selection.pin.clone()).flatten(),
            &ctx.admitted.trace.request_id,
            ctx.generations(),
            arrived,
        ) {
            self.router.report(report).await;
        }
        retry_in_place
    }

    /// The router's own answer when an account's authentication failure is the request's last word: the
    /// untimed exhaustion body, so the client sees no account and no reason. `release` is the fresh pin this
    /// request created, sent before the answer as the forwarded error would have sent it while the router's
    /// mailbox has room. On a full one it waits on a tracked task, which holds the request's guards and which a
    /// client that leaves does not end. `auth_marked` is whether this pass marked the account `reauth_required`.
    async fn authentication_exhausted(
        &self,
        ctx: &mut Responding<'_>,
        mut outcome: RelayOutcome,
        release: Option<Renewal>,
        auth_marked: bool,
    ) -> Response {
        let mut waiting = Waiting::default();
        if let Some(release) = release {
            release.release(&mut waiting);
        }
        ctx.ending(EXHAUSTED);
        let _guards = self.after_answer(waiting, ctx.guards());
        let mut failure = exhaustion_failure(&Exhaustion::Untimed, (self.clock)());
        // A probe bound to its account never reaches the selector's exhaustion, so its own answer names the mark,
        // which refuses the probe alone.
        if ctx.admitted.trace.kind == Kind::Probe && auth_marked {
            outcome.obstacle = Some(ProbeObstacle::ReauthRequired);
            failure.class = FailureClass::Rejected;
        }
        self.answer_failure(ctx.admitted.trace, failure, outcome)
            .await
    }

    /// The report a pinned answer sends at its end: a renewal, or the release of a pin this request created and
    /// answered with a client error.
    fn renewal(&self, ctx: &Responding<'_>) -> Option<Renewal> {
        ctx.selection.pin.as_ref().map(|pin| Renewal {
            router: self.router.clone(),
            pin: pin.clone(),
            kind: ctx.admitted.trace.kind,
            cache_ttl_ms: ctx
                .cache_ttl_ms
                .or(ctx.admitted.markers_ttl_ms)
                .unwrap_or(DEFAULT_CACHE_TTL_MS),
            // True where the selection created the pin rather than renewing one that already served.
            fresh: !ctx.selection.trace.renewed,
            class: ctx.admitted.class,
            generations: ctx.generations(),
        })
    }

    /// The conversation report a committed answer sends once its usage is known: every fact the request knows,
    /// whatever the cache did and whether or not the request holds a pin, so a marker-less conversation still
    /// links its turns. `None` for a token count, which writes no cache.
    fn affinity(&self, ctx: &Responding<'_>) -> Option<AffinityFacts> {
        if ctx.admitted.trace.kind == Kind::CountTokens {
            return None;
        }
        let root = ctx.admitted.session_id.to_string();
        // An auxiliary request leaves no content entry: the client's quota probe has one message every probe of
        // the key shares, so an entry under it would read the next session's probe as a fork of this one. Its
        // static boundaries still land, a cache of their own the next probe of the same shape reads.
        let auxiliary = ctx.admitted.auxiliary;
        let ttls = marker_ttls(ctx.body);
        let static_hold_ttls = ctx.admitted.chains.static_hold_ttls(&ttls);
        Some(AffinityFacts {
            router: self.router.clone(),
            pending: self.pending_reports.clone(),
            entrypoint: ctx.admitted.identity.entrypoint.clone(),
            judged: ctx.selection.judged.clone(),
            remembers: ctx.diagnostics.is_some() && ctx.admitted.trace.kind != Kind::Probe,
            report: AffinityReport {
                account_id: ctx.account.id.clone(),
                incarnation: ctx.account.incarnation,
                key_id: ctx.admitted.key.id.clone(),
                key_generation: ctx.admitted.key.created_at,
                canonical_model: ctx.admitted.identity.canonical_model.clone(),
                lane: ctx.admitted.lane.clone(),
                root,
                static_boundaries: ctx.admitted.chains.static_boundaries.clone(),
                message_boundaries: if auxiliary {
                    Arc::default()
                } else {
                    ctx.admitted.chains.message_boundaries.clone()
                },
                static_sizes: ctx.admitted.chains.static_sizes.clone(),
                static_hold_ttls,
                static_ttl_ms: ttls.tiers.0,
                message_ttl_ms: ttls.tiers.1,
                cache_touched: false,
                prefix_tokens: 0,
                now: 0,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                uniform_ttl_ms: ttls.uniform,
                request_id: ctx.admitted.trace.request_id.clone(),
                seq: ctx.seq,
                attempt: u32::from(ctx.attempt),
                message_id: None,
            },
        })
    }

    /// For a rejection forwarded with no renewal: the release of the pin this request created, when the status
    /// is a client error that ends it, and nothing otherwise, so the pin a renewal would have kept stays as it is.
    fn release_on(&self, ctx: &Responding<'_>, status: u16) -> Option<Renewal> {
        self.renewal(ctx).filter(|renewal| renewal.releases(status))
    }

    /// How long to wait before trying the same account again, for a fail-over this leg can wait out instead: a
    /// portable request, a throttle the upstream timed with a `Retry-After` at or under the pool's bound that
    /// ends before the request's deadline, no mark on the account, and no retry in place on this leg yet.
    /// Anything else fails over.
    fn retry_in_place(
        &self,
        ctx: &Responding<'_>,
        head: &ResponseHead,
        date: Option<i64>,
        cooldown: Option<&Cooldown>,
        mark: Option<AccountState>,
        now: i64,
    ) -> Option<Duration> {
        let cooldown = cooldown?;
        if !ctx.admitted.portability.is_portable()
            || mark.is_some()
            || !ctx.can_retry_in_place
            || cooldown.window != phoebis_routing::RETRY_AFTER_WINDOW
            || retry_after(head, date, now).is_none()
        {
            return None;
        }
        let delay = cooldown.wait_from(now);
        let delay = Duration::from_millis(u64::try_from(delay).unwrap_or(0));
        // The deadline bounds this wait as it bounds the refresh ladder's: the retry a longer wait leads to would be
        // submitted after the request is due its answer, with its buffers held all the while, so the request moves on
        // at once instead.
        let left = ctx.admitted.deadline.map(|deadline| {
            Duration::from_millis(u64::try_from(deadline.saturating_sub(now)).unwrap_or(0))
        });
        (delay <= ctx.admitted.retry_in_place && left.is_none_or(|left| delay < left))
            .then_some(delay)
    }

    /// The answer to a response that arrived for an account that is no longer there.
    async fn canceled(
        &self,
        ctx: &Responding<'_>,
        head: &ResponseHead,
        written_at: i64,
    ) -> Response {
        ctx.answers();
        ctx.admitted
            .trace
            .head(
                ctx.attempt,
                head,
                None,
                AttemptOutcome::Canceled,
                None,
                written_at,
                (self.clock)(),
            )
            .await;
        self.canceled_after_head(ctx, head.status).await
    }

    /// The caller's answer once the account left the router after this attempt's head was published: the request
    /// completes `canceled` and the attempt keeps the outcome its head recorded, since a second head for the same
    /// attempt would overwrite that outcome in the ledger.
    async fn canceled_after_head(&self, ctx: &Responding<'_>, status: u16) -> Response {
        self.answer_failure(ctx.admitted.trace, ACCOUNT_CANCELED, ctx.outcome(status))
            .await
    }
}

/// What one attempt's response half reads about the request it belongs to.
pub(super) struct Responding<'a> {
    pub(super) account: &'a AccountRow,
    /// What admission read about the request, which every pass of every leg shares.
    pub(super) admitted: &'a Admitted<'a>,
    pub(super) attempt: u8,
    /// The body as this pass sends it upstream, after the TTL rewrite, whose markers a committed answer's affinity
    /// report reads.
    pub(super) body: &'a [u8],
    /// The TTL this pass's body was coupled to, for the outcome the response half builds; `None` off the policy.
    pub(super) cache_ttl_ms: Option<i64>,
    /// Whether this leg has not retried in place yet: one retry per leg.
    pub(super) can_retry_in_place: bool,
    pub(super) cancel: &'a CancellationToken,
    pub(super) credential_generation: u64,
    /// The source of the member on this pass's body, read for the completion event, the session memory's hook and
    /// the affinity report's id: an answer is remembered only for a request that carried or received the member.
    pub(super) diagnostics: Option<DiagnosticsSource>,
    /// `RelayOutcome::diagnostics_named` for this pass's body.
    pub(super) diagnostics_named: bool,
    /// The request's end report, which a committed stream takes into its body with the ticket.
    pub(super) end_guard: &'a mut Option<EndGuard>,
    /// The funding ordinal the selection's claim answered, `None` off a `funding_required` account. Every pass of the
    /// leg reports a retry's success under it, since each one went out under the mark the claim found.
    pub(super) funding_ordinal: Option<u64>,
    /// The leg's head report, which the pass that learns the leg's answer sends.
    pub(super) head: &'a mut Option<HeadGuard>,
    /// The holder of the account id that this leg read the session memory for, under which its answer is remembered.
    pub(super) holder: MemoryHolder,
    /// The attempt's own additions, body and head, that a 400 might name.
    pub(super) injected: &'a [Injected],
    pub(super) replayed: bool,
    /// The selection that chose this leg's account, whose pin, judged value, shared windows and trace the response
    /// half reads.
    pub(super) selection: &'a Selection,
    /// The decision that selected this leg's account, its `seq` among the request's selections. Every pass of the
    /// leg answers under it.
    pub(super) seq: u32,
    /// The items that this leg's strip took off, empty ahead of it. The head of this pass says whether the strip
    /// cleared the refusal. A strip retry is the router correcting its own edit on the same account, never a failover,
    /// and a leg strips only while this list is empty: the one-round rule is the only gate.
    pub(super) stripped: &'a [Injected],
    /// The source of the thinking-binding beta on this pass's head, read for the completion event.
    pub(super) thinking_diagnostics: Option<DiagnosticsSource>,
    /// This pass's account ticket, which a committed stream takes into its body.
    pub(super) ticket: Option<AccountTicket>,
}

impl Responding<'_> {
    /// Called where this pass's head becomes the client's answer, never for one the leg strips, replays, retries in
    /// place or fails over, so a client that leaves from here on completes on the charge answer the relay's own
    /// completion of that answer carries.
    fn answers(&self) {
        self.admitted.trace.on_head(self.charge());
    }

    fn charge(&self) -> Option<JudgedCharge> {
        self.selection.judged.as_ref().map(|judged| judged.charge)
    }

    fn generations(&self) -> Generations {
        Generations {
            incarnation: self.account.incarnation,
            lifecycle: self.account.lifecycle_generation,
            credential: self.credential_generation,
        }
    }

    /// This pass's outcome under `status`, with the leg's facts stamped on it. The upstream compared this leg's body
    /// even where the account left after the head, so a canceled completion names the member's source as the head's
    /// outcome does, and the beta's beside it.
    fn outcome(&self, status: u16) -> RelayOutcome {
        RelayOutcome {
            account_id: self.account.id.clone(),
            upstream_status: status,
            written: true,
            pin_epoch: self.selection.pin.as_ref().map(|pin| pin.epoch),
            cache_ttl_ms: self.cache_ttl_ms,
            diagnostics: self.diagnostics,
            diagnostics_named: self.diagnostics_named,
            thinking_diagnostics: self.thinking_diagnostics,
            // The drop guard takes the word only at `Responding::answers`, since the leg may still retry or fail over
            // past this head.
            judged: self.charge(),
            ..self.admitted.outcome(self.attempt)
        }
    }

    /// The ticket and the end report for a body that outlives the response half, so they are released when it
    /// ends.
    fn guards(&mut self) -> Guards {
        Guards {
            _account: self.ticket.take(),
            end: self.end_guard.take(),
        }
    }

    /// The cause the end report carries for an answer this pass ends the request with.
    fn ending(&mut self, cause: &'static str) {
        ending(self.end_guard, cause);
    }
}

/// What the response half decided the account loop should do next.
pub(super) enum Next {
    /// This account is finished; another one takes the request. `auth_marked` is whether this leg marked the
    /// account `reauth_required`.
    FailOver {
        auth_marked: bool,
    },
    /// The refreshed token goes back to the same account.
    Replay(Credential),
    Respond(Response),
    /// A short throttle: wait this long and try again on the same account with the same credential.
    RetryInPlace(Duration),
    /// A 400 named these items; strip them and try again on the same account.
    Strip(Vec<Injected>),
}

/// What a failover reports.
struct FailOver<'a> {
    arrived: i64,
    cooldown: Option<Cooldown>,
    head: &'a ResponseHead,
    mark: Option<(AccountState, StateCause)>,
    moves_pin: bool,
    rate_limit_event: bool,
    reading: &'a HeadReading,
    text: Option<&'a [u8]>,
}

/// What the verdict reads of the upstream's answer.
struct HeadRead<'a> {
    commit: Option<&'a Commit>,
    cut: bool,
    head: &'a ResponseHead,
    head_at: i64,
    rate_limit_event: bool,
    reading: &'a HeadReading,
    text: Option<&'a [u8]>,
    written_at: i64,
}

struct Judged {
    arrived: i64,
    auth_failed: bool,
    verdict: Verdict,
}

/// How the refresh ladder of a rejected token ended.
enum Ladder {
    /// The account left the router during the wait.
    Canceled,
    /// No token came: the mark to report, and whether the pin moves.
    Ended {
        mark: Option<(AccountState, StateCause)>,
        moves_pin: bool,
    },
    Refreshed(Credential),
}

/// Why the upstream's answer gave nothing to judge.
enum Unread {
    /// The account left the router meanwhile.
    Canceled,
    Failed(TransportError),
}

/// The attempt outcome the verdict on a head implies. `rate_limit_event` is a held stream whose first event is a
/// `rate_limit_error`.
fn attempt_outcome(verdict: &Verdict, status: u16, rate_limit_event: bool) -> AttemptOutcome {
    match verdict {
        Verdict::Refresh => AttemptOutcome::AuthFailed,
        Verdict::Commit if status < 400 => AttemptOutcome::Succeeded,
        Verdict::Commit => AttemptOutcome::UpstreamError,
        Verdict::FailOver { .. } if status == 429 || rate_limit_event => {
            AttemptOutcome::RateLimited
        }
        Verdict::FailOver {
            mark: Some((AccountState::ReauthRequired, _)),
            ..
        } => AttemptOutcome::AuthFailed,
        Verdict::FailOver { .. } => AttemptOutcome::UpstreamError,
        Verdict::StripInjected(_) => AttemptOutcome::UpstreamError,
    }
}

/// Whether a strip on this request says anything about the account past this leg. A `count_tokens` request injects
/// nothing at all, and a probe replays a recipe on the account's behalf, so the strip of either has nothing to latch.
/// The strip retry still corrects this leg's own edit.
fn latches(trace: &Trace) -> bool {
    trace.kind == Kind::Inference
}

/// The drained body decoded once: the classification table reads it as JSON, and a body drained whole is what
/// `forward_buffered` sends. An error is a payload that does not decode or does not fit. `cut` is a body the drain
/// stopped reading at the bound: its coded stream ends early and its text may run past the bound, so this is what
/// decoded up to there, as far as the bound, for the classification alone, since the forward sends the raw prefix
/// through its own decoder.
fn decode_drained(head: &ResponseHead, raw: &Bytes, cut: bool) -> Result<Bytes, TransportError> {
    let coding = encoding(head)?;
    if matches!(coding, Encoding::Identity) {
        return Ok(raw.clone());
    }
    let mut decoder = decoder(coding);
    let mut out = Vec::new();
    let fed = raw
        .chunks(DECODE_PIECE)
        .try_for_each(|piece| decoder.feed_into(&mut out, piece, MAX_BUFFERED_BODY));
    // The end of a cut stream was never read, so a finish would refuse the whole copy for a trailer it cannot have.
    if !cut {
        fed?;
        decoder.finish_into(&mut out, MAX_BUFFERED_BODY)?;
    }
    Ok(Bytes::from(out))
}
