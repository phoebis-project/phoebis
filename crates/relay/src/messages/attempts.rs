//! The waits of the attempt loop and the answer of an exhausted pool, for the words "and the selection takes over" of
//! the section "Admission" of `docs/site/relay.md`.

use std::time::Duration;

use axum::response::Response;
use phoebis_bus::Kind;
use phoebis_routing::{Exhaustion, PinnedObstacle, BUDGET_WINDOW};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::{Admitted, ProbeObstacle, Relay};
use crate::dispatch::until_canceled;
use crate::errors::{accounts_at_cap, FailureClass};
use crate::exhaustion::{exhaustion_failure, exhaustion_response};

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

impl Relay {
    /// The answer for a pool with nothing to select, the outcome carrying the exhaustion's code. `at_cap` answers
    /// an untimed exhaustion as a pool whose accounts are all at their in-flight cap; `auth_marked` is whether a
    /// leg of this request marked its account for re-authentication.
    pub(super) async fn exhausted(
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
pub(super) fn body_tokens(raw: &[u8]) -> u64 {
    (raw.len() / 4) as u64
}
