//! The keepalive's plan for one agent: the probes that its ceilings still let through when no new turn comes, and what
//! ends them. The walk reads the functions that `Engine::step` reads, so the session route and the scheduler agree.

use crate::sessions::state::{Agent, Session, SessionKey, SessionsState, MAIN_AGENT};
use crate::warming::agent::{warming_if_held_ref, AgentWarming};
use crate::warming::breakeven::Ceilings;
use crate::warming::causes::Reason;
use crate::warming::gate::Verdict;
use crate::warming::probe::{
    horizon_lifted_at, idle_ends_at, last_request_at, verdict_with_probe_end,
};
use crate::warming::state::WarmingState;
use crate::warming::view::{retries, RecipeState};

/// What the keepalive does for one agent when no new turn comes.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct Plan {
    /// The canonical model of the record's recipe, `None` where the record holds no recipe.
    pub model: Option<String>,
    /// The first counted probe that lies after the read's instant.
    pub next_probe_at: Option<i64>,
    pub final_probe_at: Option<i64>,
    /// The expiry that the final probe gives the entry, `None` where the plan sends no probe.
    pub cold_at: Option<i64>,
    pub last_probe_at: Option<i64>,
    pub stop: Stop,
}

/// What ends the probes: the verdict that ended the walk, or the reason in force on a record that sends none.
#[derive(Clone, Copy)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct Stop {
    pub reason: Reason,
    /// The length of the ceiling, `None` for a reason that is no ceiling and on a record with no ceilings.
    pub limit_ms: Option<i64>,
    pub break_even: bool,
}

impl Stop {
    fn of(reason: Reason, ceilings: Option<&Ceilings>) -> Stop {
        let limit = ceilings.and_then(|ceilings| ceilings.limit_of(reason));
        Stop {
            reason,
            limit_ms: limit.map(|(limit_ms, _)| limit_ms),
            break_even: limit.is_some_and(|(_, break_even)| break_even),
        }
    }
}

impl WarmingState {
    /// The plan of the main agent of the session `key` at `now`, `None` where the engine holds no warming record for
    /// it. The main agent alone, since the status line and the companion protocol state the plan for main.
    pub(crate) fn plan(
        &self,
        sessions: &SessionsState,
        key: &SessionKey,
        now: i64,
    ) -> Option<Plan> {
        let warming = warming_if_held_ref(&self.agents, sessions, key, MAIN_AGENT)?;
        let session = &sessions.entries[key];
        // The tick lapses a recipe whose entry expires at or ahead of its due time, so that probe is never sent.
        let first = warming
            .due_at()
            .filter(|first| warming.expires.is_none_or(|expires| *first < expires));
        let walk = warming
            .ceilings
            .as_ref()
            .filter(|_| probes(warming))
            .zip(first)
            .map(|(ceilings, first)| {
                walk(
                    warming,
                    session,
                    &session.agents[MAIN_AGENT],
                    ceilings,
                    first,
                    now,
                )
            })
            .unwrap_or(Walk::stopped(warming.reason));
        Some(Plan {
            model: warming
                .current
                .as_ref()
                .map(|_| warming.canonical_model.clone()),
            next_probe_at: walk.next_probe_at,
            final_probe_at: walk.final_probe_at,
            cold_at: walk.cold_at,
            last_probe_at: warming.last_probe_at,
            stop: Stop::of(walk.stop, warming.ceilings.as_ref()),
        })
    }
}

/// Whether the scheduler probes the recipe at its due time while no ceiling stops it: a recipe that an open compaction
/// holds waits for the compaction, and a gate's hold withholds each probe.
fn probes(warming: &AgentWarming) -> bool {
    warming.current.is_some()
        && warming.compaction.is_none()
        && (warming.view_state() == RecipeState::Retained
            || warming.reason == Reason::Horizon
            || (warming.retry_at.is_some() && retries(warming.reason)))
}

/// The probes that a walk counted and the reason that ended it.
struct Walk {
    next_probe_at: Option<i64>,
    final_probe_at: Option<i64>,
    cold_at: Option<i64>,
    stop: Reason,
}

impl Walk {
    /// A walk that counted no probe.
    fn stopped(stop: Reason) -> Walk {
        Walk {
            next_probe_at: None,
            final_probe_at: None,
            cold_at: None,
            stop,
        }
    }
}

/// The probes of the recipe from its due time `first` on, read at each instant on a copy of the agent as the tick reads
/// the agent there. The attended reading and the session's last real request of `now` stand for the whole walk, the
/// forecast for a client that goes on running with its heartbeats and sends nothing.
fn walk(
    warming: &AgentWarming,
    session: &Session,
    agent: &Agent,
    ceilings: &Ceilings,
    first: i64,
    now: i64,
) -> Walk {
    let attended = session.attended_at(now);
    let last_request = last_request_at(agent, warming);
    let verdict_at = |copy: &Agent, at: i64| {
        verdict_with_probe_end(
            copy,
            last_request,
            attended,
            session.last_real_at,
            ceilings,
            at,
        )
        .0
    };
    let mut copy = agent.clone();
    let mut walk = Walk::stopped(warming.reason);
    let mut at = first;
    loop {
        // The tick ends each part as it passes, so a later part's end reads the park the earlier one left.
        while let Some(held) = copy.park {
            let Some(part) = [held.park.deadline(), held.park.wake_at()]
                .into_iter()
                .flatten()
                .filter(|part| *part <= at)
                .min()
            else {
                break;
            };
            if held.park.deadline() == Some(part) {
                // The tick ends the recipe where the park's own ceiling and the idle window end ahead of the deadline,
                // and a walk that went on would count probes of a recipe that is gone.
                let parked_end = held.began.saturating_add(ceilings.parked_ms);
                let end = idle_ends_at(&copy, attended, session.last_real_at, ceilings, parked_end)
                    .unwrap_or(parked_end);
                if end < part
                    && matches!(
                        verdict_at(&copy, end),
                        Verdict::IdleLimit | Verdict::ParkedLimit
                    )
                {
                    at = end;
                    break;
                }
            }
            copy.end_passed_park(part);
        }
        match verdict_at(&copy, at) {
            Verdict::Probe => {
                // A probe in flight leaves `due_at` at its dispatch, which is past and no next probe.
                if at > now && walk.next_probe_at.is_none() {
                    walk.next_probe_at = Some(at);
                }
                walk.final_probe_at = Some(at);
                let expires = at.saturating_add(warming.ttl_ms);
                walk.cold_at = Some(expires);
                let next = warming.due_from(expires);
                // The build's timing leads by less than each TTL, but a debug variable of the test build can set a lead
                // at the TTL, and a walk that does not advance would hold the engine's lock for good.
                if next <= at {
                    return walk;
                }
                at = next;
            }
            Verdict::Horizon => {
                // The scheduler lifts the hold when the wake comes inside the horizon, and sends the probe that is due
                // where the entry is still warm then.
                let lifted = horizon_lifted_at(&copy, ceilings);
                if walk
                    .cold_at
                    .or(warming.expires)
                    .is_none_or(|expiry| lifted >= expiry)
                {
                    walk.stop = Reason::Horizon;
                    return walk;
                }
                at = lifted;
            }
            Verdict::IdleLimit => {
                walk.stop = Reason::IdleLimit;
                return walk;
            }
            Verdict::ParkedLimit => {
                walk.stop = Reason::ParkedLimit;
                return walk;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::sessions::events::{EventReport, Reported};
    use crate::sessions::state::{agent_mut, AgentState, HeldPark, Park, ParkKind, MAIN_AGENT};
    use crate::warming::agent::warming_mut;
    use crate::warming::config::KeepaliveTiming;
    use crate::warming::observation::Observation;
    use crate::warming::recipe::Recipe;
    use crate::warming::savings::{AttemptFunding, RowClient};

    /// Midnight UTC of the day that the cases run on.
    const DAY: i64 = 1_795_996_800_000;
    const HOUR: i64 = 3_600_000;
    const MODEL: &str = "claude-sonnet-4-5";

    /// `h:m:s` on the cases' day.
    fn clock(h: i64, m: i64, s: i64) -> i64 {
        DAY + ((h * 60 + m) * 60 + s) * 1_000
    }

    /// The idle ceiling of 3 h 30 min beside `parked_ms` and `horizon_ms`, none of them the break-even.
    fn ceilings(parked_ms: i64, horizon_ms: i64) -> Ceilings {
        Ceilings {
            idle_ms: 12_600_000,
            parked_ms,
            horizon_ms,
            break_even_ms: 20 * HOUR,
            idle_share: 0.0,
        }
    }

    fn observation() -> Observation {
        Observation {
            id: "o".into(),
            attempt: 1,
            started: 0,
            received_at: 0,
            recipe: Recipe {
                body: Bytes::new(),
                headers: Vec::new(),
                model: MODEL.into(),
                ttl_ms: HOUR,
                size: 0,
                static_hash: None,
                tail_hash: None,
                fast: false,
            },
            ready: true,
            expected: 0,
            ttl_ms: HOUR,
            prior: None,
            poisoned: false,
            dispatched_ms: None,
            funding: AttemptFunding::default(),
            prev_req: None,
            client: RowClient::default(),
        }
    }

    /// An attended session whose main agent is idle since `last_active`, and its recipe on an entry of one hour that
    /// expires at `expires`, scheduled with a lead of 6 minutes and no share of the jitter under `ceilings`.
    fn idle_main(
        last_active: i64,
        expires: i64,
        ceilings: Ceilings,
    ) -> (SessionsState, WarmingState, SessionKey) {
        let key: SessionKey = ("key".into(), "session".into());
        let mut sessions = SessionsState::new(8, 8, 7 * 24 * HOUR);
        let report = EventReport {
            session_id: key.1.clone(),
            instance_id: "instance".into(),
            sequence: 1,
            event: Reported::Heartbeat,
        };
        sessions.register(&key, 1, &report, true, last_active);
        let agent = agent_mut(&mut sessions.entries, &key, MAIN_AGENT).unwrap();
        agent.state = AgentState::Idle;
        agent.last_activity = last_active;
        let mut warming = WarmingState::new(KeepaliveTiming::default(), usize::MAX);
        let mut record = AgentWarming::new(last_active, KeepaliveTiming::default());
        record.current = Some(observation());
        record.canonical_model = MODEL.into();
        record.ttl_ms = HOUR;
        record.expires = Some(expires);
        record.jitter_frac = 0.0;
        record.reason = Reason::Scheduled;
        record.ceilings = Some(ceilings);
        warming
            .agents
            .entry(key.clone())
            .or_default()
            .insert(MAIN_AGENT.into(), record);
        (sessions, warming, key)
    }

    fn park(sessions: &mut SessionsState, key: &SessionKey, began: i64, park: Park) {
        let agent = agent_mut(&mut sessions.entries, key, MAIN_AGENT).unwrap();
        agent.state = AgentState::Parked;
        agent.park = Some(HeldPark { began, park });
    }

    fn record<'w>(warming: &'w mut WarmingState, key: &SessionKey) -> &'w mut AgentWarming {
        warming_mut(&mut warming.agents, key, MAIN_AGENT).unwrap()
    }

    fn plan_at(
        sessions: &SessionsState,
        warming: &WarmingState,
        key: &SessionKey,
        now: i64,
    ) -> Plan {
        warming.plan(sessions, key, now).unwrap()
    }

    #[test]
    fn the_final_probe_is_the_last_one_ahead_of_the_idle_end() {
        let (sessions, warming, key) =
            idle_main(clock(14, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
        assert_eq!(
            plan_at(&sessions, &warming, &key, clock(14, 30, 0)),
            Plan {
                model: Some(MODEL.into()),
                next_probe_at: Some(clock(14, 54, 0)),
                final_probe_at: Some(clock(16, 42, 0)),
                cold_at: Some(clock(17, 42, 0)),
                last_probe_at: None,
                stop: Stop {
                    reason: Reason::IdleLimit,
                    limit_ms: Some(12_600_000),
                    break_even: false,
                },
            }
        );
    }

    #[test]
    fn a_park_that_passes_hands_the_walk_to_the_idle_window() {
        let (mut sessions, warming, key) =
            idle_main(clock(10, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
        park(
            &mut sessions,
            &key,
            clock(13, 0, 0),
            Park::new(ParkKind::Background, Some(clock(14, 58, 0)), None),
        );
        let plan = plan_at(&sessions, &warming, &key, clock(14, 30, 0));
        assert_eq!(
            (plan.final_probe_at, plan.stop.reason),
            (Some(clock(17, 36, 0)), Reason::IdleLimit)
        );
    }

    #[test]
    fn a_parks_own_ceiling_ahead_of_its_deadline_ends_the_walk() {
        let (mut sessions, warming, key) =
            idle_main(clock(10, 0, 0), clock(15, 30, 0), ceilings(2 * HOUR, HOUR));
        park(
            &mut sessions,
            &key,
            clock(13, 0, 0),
            Park::new(ParkKind::Background, Some(clock(15, 10, 0)), None),
        );
        let plan = plan_at(&sessions, &warming, &key, clock(14, 30, 0));
        assert_eq!(
            (
                plan.next_probe_at,
                plan.final_probe_at,
                plan.cold_at,
                plan.stop
            ),
            (
                None,
                None,
                None,
                Stop {
                    reason: Reason::ParkedLimit,
                    limit_ms: Some(7_200_000),
                    break_even: false,
                }
            )
        );
    }

    #[test]
    fn an_idle_window_that_ends_between_the_parks_ceiling_and_its_deadline_ends_the_walk() {
        // The park's ceiling ends at 15:00, the idle window at 15:30 and the command at 15:40, and the probe behind the
        // one at 14:54 falls due at 15:48.
        let (mut sessions, warming, key) =
            idle_main(clock(12, 0, 0), clock(15, 0, 0), ceilings(2 * HOUR, HOUR));
        park(
            &mut sessions,
            &key,
            clock(13, 0, 0),
            Park::new(ParkKind::Background, Some(clock(15, 40, 0)), None),
        );
        let plan = plan_at(&sessions, &warming, &key, clock(14, 30, 0));
        assert_eq!(
            (plan.final_probe_at, plan.stop.reason),
            (Some(clock(14, 54, 0)), Reason::IdleLimit)
        );
    }

    #[test]
    fn a_horizon_hold_goes_on_where_the_wake_lifts_it_ahead_of_the_expiry() {
        let held_until = |wake: i64| {
            let (mut sessions, mut warming, key) =
                idle_main(clock(10, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
            park(
                &mut sessions,
                &key,
                clock(13, 0, 0),
                Park::new(ParkKind::Scheduled, None, Some(wake)),
            );
            record(&mut warming, &key).reason = Reason::Horizon;
            plan_at(&sessions, &warming, &key, clock(14, 30, 0))
        };
        let lifted = held_until(clock(15, 57, 0));
        assert_eq!(
            (
                lifted.next_probe_at,
                lifted.final_probe_at,
                lifted.stop.reason
            ),
            (
                Some(clock(14, 57, 0)),
                Some(clock(18, 33, 0)),
                Reason::IdleLimit
            ),
            "the wake ends the park and starts an idle window"
        );
        let cold = held_until(clock(16, 10, 0));
        assert_eq!(
            (
                cold.next_probe_at,
                cold.final_probe_at,
                cold.cold_at,
                cold.stop
            ),
            (
                None,
                None,
                None,
                Stop {
                    reason: Reason::Horizon,
                    limit_ms: Some(3_600_000),
                    break_even: false,
                }
            )
        );
    }

    #[test]
    fn a_recipe_under_a_gates_hold_sends_no_probe() {
        let (sessions, mut warming, key) =
            idle_main(clock(14, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
        record(&mut warming, &key).reason = Reason::Budget;
        let plan = plan_at(&sessions, &warming, &key, clock(14, 30, 0));
        assert_eq!(
            (
                plan.next_probe_at,
                plan.final_probe_at,
                plan.cold_at,
                plan.stop
            ),
            (
                None,
                None,
                None,
                Stop {
                    reason: Reason::Budget,
                    limit_ms: None,
                    break_even: false,
                }
            )
        );
    }

    #[test]
    fn an_armed_retry_is_the_next_probe() {
        let (sessions, mut warming, key) =
            idle_main(clock(14, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
        let retrying = record(&mut warming, &key);
        retrying.reason = Reason::RetryableProbeError;
        retrying.retry_at = Some(clock(14, 56, 0));
        assert_eq!(
            plan_at(&sessions, &warming, &key, clock(14, 55, 0)).next_probe_at,
            Some(clock(14, 56, 0))
        );
    }

    #[test]
    fn a_retry_due_at_the_expiry_is_no_probe() {
        let (sessions, mut warming, key) =
            idle_main(clock(14, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
        let behind = record(&mut warming, &key);
        behind.reason = Reason::LedgerBehind;
        behind.retry_at = Some(clock(15, 0, 0));
        let plan = plan_at(&sessions, &warming, &key, clock(14, 58, 0));
        assert_eq!(
            (
                plan.next_probe_at,
                plan.final_probe_at,
                plan.cold_at,
                plan.stop
            ),
            (
                None,
                None,
                None,
                Stop {
                    reason: Reason::LedgerBehind,
                    limit_ms: None,
                    break_even: false,
                }
            ),
            "the tick lapses the recipe at the expiry, so the cold instant is the entry's own"
        );
    }

    #[test]
    fn a_probe_in_flight_is_no_next_probe() {
        let (sessions, mut warming, key) =
            idle_main(clock(14, 0, 0), clock(15, 0, 0), ceilings(4 * HOUR, HOUR));
        let probing = record(&mut warming, &key);
        probing.reason = Reason::Probing;
        probing.in_flight = true;
        assert_eq!(
            plan_at(&sessions, &warming, &key, clock(14, 54, 20)).next_probe_at,
            Some(clock(15, 48, 0))
        );
    }
}
