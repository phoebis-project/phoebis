//! The guards whose drop reports the end of a request, of a leg or of a head entry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use phoebis_oauth::Clock;
use phoebis_routing::{AccountTicket, Report, RouterHandle};
use tokio::sync::watch;
use tokio_util::task::TaskTracker;

/// The words `Report::Ended` names for how a request ended without a committed usage.
pub(crate) const CANCELED: &str = "canceled";
pub(crate) const EXHAUSTED: &str = "exhausted";
pub(crate) const REFUSED: &str = "refused";
pub(crate) const TRANSPORT_ERROR: &str = "transport_error";

/// The request's end report, armed before its first selection is enqueued and held across its wire attempts: a
/// failover's selection replaces the booking under the request's id, a retry in place or a refresh pass keeps it,
/// and the guard reports once, when the request ends. A committed usage disarms it, since the usage releases the
/// booking itself. Every other end sends `Report::Ended` from the drop, with the cause the end set and `canceled`
/// for an end that set none: a client gone before any verdict.
pub(crate) struct EndGuard {
    router: RouterHandle,
    /// Where the report runs when the mailbox is full, so a shutdown waits for it.
    bodies: TaskTracker,
    clock: Clock,
    request_id: String,
    attempt: u32,
    cause: &'static str,
    armed: bool,
}

impl EndGuard {
    pub(super) fn armed(
        router: RouterHandle,
        bodies: TaskTracker,
        clock: Clock,
        request_id: String,
    ) -> EndGuard {
        EndGuard {
            router,
            bodies,
            clock,
            request_id,
            attempt: 1,
            cause: CANCELED,
            armed: true,
        }
    }

    /// A pass that dispatches again: its attempt, with the cause back at the default, since the pass has not ended.
    pub(super) fn rearm(&mut self, attempt: u8) {
        self.attempt = u32::from(attempt);
        self.cause = CANCELED;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for EndGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let report = Report::Ended {
            request_id: self.request_id.clone(),
            attempt: self.attempt,
            at: (self.clock)(),
            cause: self.cause,
        };
        report_on(&self.router, &self.bodies, report);
    }
}

/// Sends a guard's report from its drop, on a task of `bodies` where the mailbox is full.
fn report_on(router: &RouterHandle, bodies: &TaskTracker, report: Report) {
    // A control fact takes a slot behind whatever waits in the mailbox, the request's own selection included, so a
    // booking lands before the release that follows it.
    if let Err(report) = router.try_report(report) {
        let router = router.clone();
        bodies.spawn(async move {
            router.report(*report).await;
        });
    }
}

/// Sets the cause the end report will carry, on a request that arms one.
pub(super) fn ending(guard: &mut Option<EndGuard>, cause: &'static str) {
    if let Some(guard) = guard {
        guard.cause = cause;
    }
}

/// Every live inference request and probe by request id, `false` until a leg's answer is final and `true` from then
/// (a `message_start` commit, or the pass that answers the client) or from the leg's guard's drop, while a leg that
/// fails over leaves it `false` for the next leg, so a waiter held for a later attempt's mark waits for that leg's
/// head. The admission registers the entry before the first selection is enqueued, so a request a mark names always has
/// one while it lives, and the `HeadEntry` the request's scope owns removes it at every end of the request. A waiter
/// that finds no entry or `true` goes out at once and creates nothing. Nothing here outlives its request.
pub(super) type Heads = Mutex<HashMap<String, watch::Sender<bool>>>;

// A poisoned map means a prior panic happened mid-update, so an entry may not describe its request.
pub(super) const HEADS_POISONED: &str = "relay head map mutex poisoned by a prior panic";

/// A waiter's view of the entry under `request_id`, `None` where that request has ended. Creates nothing.
pub(super) fn head_of(heads: &Heads, request_id: &str) -> Option<watch::Receiver<bool>> {
    heads
        .lock()
        .expect(HEADS_POISONED)
        .get(request_id)
        .map(watch::Sender::subscribe)
}

/// One request's entry in `Heads`, registered at its admission and removed when the request's scope ends, the
/// handler's return and its drop alike, which drops the sender and wakes every waiter still on it.
pub(super) struct HeadEntry {
    heads: Arc<Heads>,
    request_id: String,
}

impl HeadEntry {
    pub(super) fn registered(heads: Arc<Heads>, request_id: &str) -> HeadEntry {
        heads
            .lock()
            .expect(HEADS_POISONED)
            .entry(request_id.to_string())
            .or_insert_with(|| watch::channel(false).0);
        HeadEntry {
            heads,
            request_id: request_id.to_string(),
        }
    }
}

impl Drop for HeadEntry {
    fn drop(&mut self) {
        // A drop during a panic's unwind must not panic again, so a poisoned map is cleaned all the same.
        self.heads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.request_id);
    }
}

/// One per leg of a turn or a probe, shared by every pass of the leg. Reports `Head` once, at the leg's final answer: a
/// `message_start` commit, or the pass whose answer goes to the client (the hold's other ends, a JSON answer, a head
/// outside 200 to 299), setting the request's `Heads` entry `true` first. A head the leg retries in place, replays or
/// strips answers nothing, since the next pass answers for the leg. Its `Drop` reports where the leg ended before
/// either (a pre-head transport error, a cancel, any early return, a failover), so the routing mark clears on every end
/// of the leg. A leg that hands the request to another leg leaves the entry `false`, so a waiter held for the next
/// landing's mark waits for that leg's head.
pub(super) struct HeadGuard {
    bodies: TaskTracker,
    clock: Clock,
    heads: Arc<Heads>,
    router: RouterHandle,
    request_id: String,
    attempt: u32,
    state: HeadState,
}

/// Where a leg stands with its head.
enum HeadState {
    /// The leg's answer is not final.
    Waiting,
    /// The leg's answer is final and its `Head` is reported.
    Answered,
    /// The leg handed the request to another leg.
    HandedOn,
}

impl HeadGuard {
    pub(super) fn waiting(
        router: RouterHandle,
        bodies: TaskTracker,
        clock: Clock,
        heads: Arc<Heads>,
        request_id: String,
        attempt: u32,
    ) -> HeadGuard {
        HeadGuard {
            router,
            bodies,
            clock,
            heads,
            request_id,
            attempt,
            state: HeadState::Waiting,
        }
    }

    /// The leg's answer is final at `at`, and no later head comes on this leg. The waiters wake first and the routing
    /// clears the mark second, so a woken request that selects again finds the mark cleared or carries its hold past a
    /// standing one.
    pub(super) fn arrived(&mut self, at: i64) {
        if matches!(self.state, HeadState::Answered) {
            return;
        }
        self.state = HeadState::Answered;
        self.answered();
        self.report(at);
    }

    /// The leg hands the request to another leg: the entry reads `false` until that leg's answer is final, and the
    /// drop reports this leg's end without reading `true`.
    pub(super) fn goes_on(&mut self) {
        if matches!(self.state, HeadState::Waiting) {
            self.state = HeadState::HandedOn;
        }
        if let Some(sender) = self
            .heads
            .lock()
            .expect(HEADS_POISONED)
            .get(&self.request_id)
        {
            sender.send_if_modified(|answered| std::mem::replace(answered, false));
        }
    }

    fn answered(&self) {
        if let Some(sender) = self
            .heads
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&self.request_id)
        {
            sender.send_replace(true);
        }
    }

    fn report(&self, at: i64) {
        let report = Report::Head {
            request_id: self.request_id.clone(),
            attempt: self.attempt,
            at,
        };
        report_on(&self.router, &self.bodies, report);
    }
}

impl Drop for HeadGuard {
    fn drop(&mut self) {
        match self.state {
            HeadState::Answered => return,
            HeadState::HandedOn => {}
            HeadState::Waiting => self.answered(),
        }
        self.report((self.clock)());
    }
}

/// The account ticket and the end report a committed stream carries to its end; dropped with the body, whichever
/// way it ends.
#[derive(Default)]
pub(crate) struct Guards {
    pub(super) _account: Option<AccountTicket>,
    /// The request's end report, sent on drop unless the body's usage disarmed it.
    pub(super) end: Option<EndGuard>,
}

impl Guards {
    /// How the body ended: a committed usage (`None`) disarms the end report, since the usage releases the booking
    /// itself, and any other end names the cause the report carries.
    pub(crate) fn ended(&mut self, cause: Option<&'static str>) {
        if let Some(guard) = self.end.as_mut() {
            match cause {
                None => guard.disarm(),
                Some(cause) => guard.cause = cause,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bare map holding one live request's entry under `r`, its answer still unknown.
    fn heads_with_r() -> Heads {
        Mutex::new(HashMap::from([(
            "r".to_string(),
            tokio::sync::watch::channel(false).0,
        )]))
    }

    #[test]
    fn a_subscriber_after_the_end_finds_no_entry_and_no_orphan() {
        let heads = heads_with_r();
        heads.lock().unwrap().remove("r");
        assert!(head_of(&heads, "r").is_none(), "the request ended");
        assert_eq!(heads.lock().unwrap().len(), 0, "the lookup creates nothing");
    }
}
