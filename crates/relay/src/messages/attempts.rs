//! The attempt loop with its waits and the answer of an exhausted pool, for the words "and the selection takes over" of
//! the section "Admission" of `docs/site/relay.md`.

use std::time::Duration;

use axum::response::Response;
use phoebis_bus::Kind;
use phoebis_routing::{
    Candidate, Exhaustion, HoldFacts, HoldReason, PinnedObstacle, Refusal, ResolveError,
    SelectRequest, SelectResult, BUDGET_WINDOW,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::guards::{ending, head_of, EndGuard, HeadEntry, EXHAUSTED, REFUSED};
use super::leg::Leg;
use super::{Admitted, Probe, ProbeObstacle, Relay, RelayOutcome, LOG_TARGET};
use crate::dispatch::until_canceled;
use crate::errors::{
    accounts_at_cap, FailureClass, KEY_REFUSED, MODEL_NOT_ALLOWED, ROUTER_UNAVAILABLE,
};
use crate::exhaustion::{exhaustion_failure, exhaustion_response};
use crate::facts::{BodyFacts, ClientHints};

/// Taken off `head_timeout` for the one deadline the attempt loop runs under, so the exhaustion answer leaves
/// before the native client's own ten minutes run out.
pub(super) const ATTEMPT_DEADLINE_MARGIN: Duration = Duration::from_secs(30);

/// The slice a held request sleeps between reads of the clock while it waits out an account's backoff.
const HOLD_TICK: Duration = Duration::from_millis(250);

/// How a wait on an account's backoff ended.
pub(super) enum Waited {
    /// The account left the router meanwhile.
    Canceled,
    Cleared,
    /// The request's deadline came before the backoff cleared.
    Deadline,
    /// The request the wait was for answered or ended before its bound.
    Head,
}

/// What the attempt loop reads of the request beside `Admitted`, which no leg reads.
pub(super) struct Selecting<'a> {
    pub(super) candidates: Vec<Candidate>,
    pub(super) facts: &'a BodyFacts,
    pub(super) hints: &'a ClientHints,
    pub(super) in_flight_cap: u32,
    pub(super) probe: Option<&'a Probe>,
    pub(super) revision: u64,
}

impl Relay {
    /// Selects an account and dispatches the request to it until a leg answers the caller, the pool is exhausted, or a
    /// selection fails or refuses the request.
    pub(super) async fn run_attempts(
        &self,
        admitted: &Admitted<'_>,
        selecting: Selecting<'_>,
    ) -> Response {
        let Selecting {
            candidates,
            facts,
            hints,
            in_flight_cap,
            probe,
            revision,
        } = selecting;
        let trace = admitted.trace;
        let key = admitted.key;
        let identity = admitted.identity;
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
        let body_tokens = body_tokens(admitted.raw);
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
                        admitted,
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
                    portability: admitted.portability,
                    bind_cause: facts.bind_cause.clone(),
                    credit_account: credit.clone(),
                    attempted: attempted.clone(),
                    now,
                    received_at: trace.received_at,
                    fallback_ms: admitted.fallback_ms,
                    revision,
                    probe: probe.map(|p| p.holder.clone()),
                    count: admitted.trace.kind == Kind::CountTokens,
                    request_class: hints.request_class.clone(),
                    context_compacted: hints.context_compacted.is_some(),
                    boundaries: facts.chains.message_boundaries.clone(),
                    client: identity.class,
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
                        .refused_admitted(admitted, attempt, ROUTER_UNAVAILABLE)
                        .await;
                }
            };
            let selection = match answer.result {
                SelectResult::Selected(selection) => selection,
                // The key the request was admitted on left the registry, or another key took its id, before the
                // selection ran: the answer is the one admission gives a key the registry does not hold, so a
                // request and a probe agree.
                SelectResult::Refused(Refusal::Key(refusal)) => {
                    tracing::debug!(
                        target: LOG_TARGET,
                        %refusal,
                        key = %key.id,
                        "a request's key was refused after admission",
                    );
                    ending(&mut end_guard, REFUSED);
                    return self.refused_admitted(admitted, attempt, KEY_REFUSED).await;
                }
                // The registry moved after admission and no longer admits this request; the answer is the one the
                // current registry would have given at admission.
                SelectResult::Refused(Refusal::Resolve(ResolveError::ModelNotAllowed)) => {
                    ending(&mut end_guard, REFUSED);
                    return self
                        .refused_admitted(admitted, attempt, MODEL_NOT_ALLOWED)
                        .await;
                }
                SelectResult::Exhausted(exhaustion) => {
                    ending(&mut end_guard, EXHAUSTED);
                    return self
                        .exhausted(
                            admitted,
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
                        .wait_for_slot(&account_id, in_flight_cap, hold_deadline)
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
                    admitted,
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
                            admitted,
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

    /// The answer for a pool with nothing to select, the outcome carrying the exhaustion's code. `at_cap` answers
    /// an untimed exhaustion as a pool whose accounts are all at their in-flight cap; `auth_marked` is whether a
    /// leg of this request marked its account for re-authentication.
    async fn exhausted(
        &self,
        admitted: &Admitted<'_>,
        attempt: u8,
        exhaustion: &Exhaustion,
        now: i64,
        at_cap: bool,
        auth_marked: bool,
    ) -> Response {
        // Each builder takes its status from `exhaustion_status` for its arm, the status the routing log's exhausted
        // row records as its `answer`.
        let mut failure = match exhaustion {
            Exhaustion::Untimed if at_cap => accounts_at_cap(admitted.retry_in_place.as_secs()),
            _ => exhaustion_failure(exhaustion, now),
        };
        let mut outcome = admitted.outcome("", 0, attempt, false, None, None);
        let reauth = admitted.trace.kind == Kind::Probe && auth_marked;
        outcome.obstacle = match exhaustion {
            Exhaustion::Timed { window, .. } if window == BUDGET_WINDOW => {
                Some(ProbeObstacle::Budget)
            }
            // A probe that tried its marked member is not one to retry, and no wait clears the mark. The
            // re-authentication reason replaces `attempted` alone: a timed answer keeps the quota pause its 429 gets,
            // a budget hold stays one, and a pinned member's other standings keep their own reasons.
            Exhaustion::Untimed if reauth && !at_cap => Some(ProbeObstacle::ReauthRequired),
            Exhaustion::Pinned {
                obstacle: PinnedObstacle::Attempted,
            } if reauth => Some(ProbeObstacle::ReauthRequired),
            Exhaustion::Pinned { obstacle } => Some((*obstacle).into()),
            _ => None,
        };
        // A probe held on the mark its leg wrote is refused for the probe alone, as one held on its pinned member's
        // standing is, so the pool's exhaustion gauge and rollups never count it.
        if matches!(outcome.obstacle, Some(ProbeObstacle::ReauthRequired)) {
            failure.class = FailureClass::Rejected;
        }
        outcome.answered(failure.code, failure.class.outcome(attempt));
        let response = exhaustion_response(exhaustion, &failure, &admitted.trace.request_id);
        self.answer(admitted.trace, response, outcome).await
    }

    /// Sleeps until the relay's clock reaches `until`, or `deadline` when that comes first, or until `head` reads the
    /// answer of the request it belongs to. The clock is read again after every `HOLD_TICK` rather than slept against
    /// once, so a clock a test steps is noticed within a tick and production time passes as it does. `None` waits to
    /// the bound: the receiver is one more wake source, never a precondition.
    pub(super) async fn wait_out(
        &self,
        until: i64,
        deadline: Option<i64>,
        cancel: &CancellationToken,
        mut head: Option<&mut watch::Receiver<bool>>,
    ) -> Waited {
        if head.as_deref().is_some_and(|head| *head.borrow()) {
            return Waited::Head;
        }
        let end = deadline.map_or(until, |deadline| deadline.min(until));
        loop {
            let now = (self.clock)();
            if now >= end {
                return if deadline.is_some_and(|deadline| deadline < until) {
                    Waited::Deadline
                } else {
                    Waited::Cleared
                };
            }
            let slice = HOLD_TICK.min(Duration::from_millis((end - now) as u64));
            let slept = match head.as_deref_mut() {
                // Any change wakes the waiter: the value moves to `true` at a leg's final answer alone, and a dropped
                // sender means the request ended.
                Some(head) => tokio::select! {
                    slept = until_canceled(tokio::time::sleep(slice), cancel) => slept,
                    _ = head.changed() => return Waited::Head,
                },
                None => until_canceled(tokio::time::sleep(slice), cancel).await,
            };
            if slept.is_none() {
                return Waited::Canceled;
            }
        }
    }
}

/// The relay's estimate of the body's prompt tokens: its bytes over four, the byte estimate the static affinity
/// entries carry, so a fresh session's rewrite is priced the way its cache entries will be read.
fn body_tokens(raw: &[u8]) -> u64 {
    (raw.len() / 4) as u64
}
