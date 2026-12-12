//! The Go events and lifecycle suites over the reporting protocol: registration, sequences, generations and leases.
mod common;
use axum::http::{HeaderMap, Request, StatusCode};
use common::*;
use phoebis_ledger::{list_routing_log, Direction, LogKinds, RoutingLogFilter, RoutingLogRow};
use phoebis_routing::{HoldReason, PinAction, PinActionKind};
use phoebis_session_engine::{
    events_router, AgentState, CompanionState, Lifecycle, Reason, RecipeState, RecipeView,
    SessionCaps, SessionFacts, EVENTS_PATH,
};
use serde_json::json;
use tokio::io::AsyncWriteExt;

/// A real request on main of `session` under `key_id`, the first of which gives the session its slot.
fn first_request(r: &Rig, key_id: &str, session: &str) {
    let mut observed = r.observed(&format!("{key_id}/{session}"), "main", BODY);
    if let phoebis_bus::Event::RequestObserved(request) = &mut observed {
        request.key_id = Some(key_id.into());
        request.key_generation = r.generation(key_id);
        request.session_id = Some(session.into());
    }
    r.engine.observe(observed);
}

#[tokio::test]
async fn the_session_bound_counts_live_sessions_only() {
    let mut rig = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 128,
            ..RigSpec::default().session_caps
        },
        ..RigSpec::default()
    })
    .await;
    // Each sends a request before its end, so the end alone is what leaves it no slot.
    for i in 0..128 {
        rig.event(session_start(&format!("s-{i}"))).await.unwrap();
        first_request(&rig, "desktop", &format!("s-{i}"));
        rig.event(session_end(&format!("s-{i}"))).await.unwrap();
    }
    let ack = rig.event(session_start("s-128")).await;
    assert!(ack.is_ok(), "128 ended sessions hold no slot: {ack:?}");
    // The rig's own bootstrap session and "s-128" hold two of the 128 slots once each sends a request, so the rest
    // of the budget is 126 before the next live-bringing start is refused.
    first_request(&rig, "desktop", "session");
    first_request(&rig, "desktop", "s-128");
    for i in 0..126 {
        rig.event(session_start(&format!("t-{i}"))).await.unwrap();
        first_request(&rig, "desktop", &format!("t-{i}"));
    }
    let refused = rig.event(session_start("t-126")).await.unwrap_err();
    assert_eq!(refused.code, "session_limit");
    let sessions = rig.engine.sessions();
    let companion = |id: &str| {
        sessions
            .iter()
            .find(|s| s.session_id == id)
            .map(|s| s.companion)
    };
    assert_eq!(
        (companion("s-0"), companion("s-2")),
        (None, Some(CompanionState::None)),
        "the registrations of s-127 and s-128 removed the ended s-0 and s-1, and the tombstone of s-2 is still read"
    );
}

#[tokio::test]
async fn a_restart_of_an_ended_session_under_a_new_instance_takes_a_slot() {
    // The rig's own bootstrap session holds one slot once it sends a request, so the cap here is two: one for
    // it, one for "a" or "b".
    let mut rig = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 2,
            ..RigSpec::default().session_caps
        },
        ..RigSpec::default()
    })
    .await;
    first_request(&rig, "desktop", "session");
    rig.event(session_start_as("a", "i1", None)).await.unwrap();
    rig.event(session_end("a")).await.unwrap();
    rig.event(session_start_as("b", "i-b", None)).await.unwrap();
    first_request(&rig, "desktop", "b");
    // The tombstone's entry exists, so a bound over "adds an entry" would let this through.
    let refused = rig
        .event(session_start_as("a", "i2", Some("i1")))
        .await
        .unwrap_err();
    assert_eq!(refused.code, "session_limit");
}

#[tokio::test]
async fn a_same_instance_recovery_of_a_live_session_takes_no_slot() {
    let mut rig = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 2,
            ..RigSpec::default().session_caps
        },
        ..RigSpec::default()
    })
    .await;
    first_request(&rig, "desktop", "session");
    rig.event(session_start_as("a", "i1", None)).await.unwrap();
    first_request(&rig, "desktop", "a");
    rig.advance(rig.lease_ms() + 1_000); // the lease lapsed; the session is live and unattended
    let ack = rig.event(session_start_as("a", "i1", None)).await;
    assert!(
        ack.is_ok(),
        "a live session's own instance re-adopts it: {ack:?}"
    );
}

/// The rig's own session has sent nothing, so it is the first of the key's sessions that hold no slot.
#[tokio::test]
async fn a_keys_registration_past_its_bound_of_sessions_that_sent_nothing_reads_session_limit() {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.event(session_start("a"))
        .await
        .expect("the key's second session with no slot");
    assert_eq!(
        r.event(session_start("b")).await.unwrap_err(),
        refusal("session_limit", 429)
    );
}

/// `a` and `b` have sent nothing, so they fill the key's bound of two sessions with no slot, and the replacement of the
/// rig's session keeps the slot that session took.
#[tokio::test]
async fn a_session_that_took_its_slot_registers_under_a_new_instance_on_a_key_at_its_bound_of_sessions(
) {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    first_request(&r, "desktop", "session");
    r.event(session_start("a")).await.unwrap();
    r.event(session_start("b")).await.unwrap();
    r.event(session_start_as("session", "next", Some("instance")))
        .await
        .expect("the replacement keeps its slot and joins neither of the key's counts");
}

/// The starts go on the rig's session, which has sent nothing, so its main and one agent fill the key's bound of two.
#[tokio::test]
async fn an_agent_start_in_a_session_with_no_slot_past_the_keys_agent_bound_reads_agent_limit() {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_agents: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.event(json!({"event": "agent_start", "agent_id": "w1"}))
        .await
        .unwrap();
    assert_eq!(
        r.event(json!({"event": "agent_start", "agent_id": "w2"}))
            .await
            .unwrap_err(),
        refusal("agent_limit", 429)
    );
}

/// The second key's session took its slots with main and one agent, so it fills the router's cap of two, and the rig's
/// session has sent nothing, so its agents count against its key's bound alone.
#[tokio::test]
async fn an_agents_start_in_a_session_with_no_slot_passes_while_the_routers_cap_of_agents_is_full()
{
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_agents: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    let laptop = r.add_key("laptop").await;
    r.event_as(
        &laptop,
        json!({"event": "session_start", "session_id": "other", "instance_id": "elsewhere"}),
    )
    .await
    .unwrap();
    r.event_as(
        &laptop,
        json!({"event": "agent_start", "session_id": "other", "instance_id": "elsewhere", "agent_id": "w1"}),
    )
    .await
    .unwrap();
    first_request(&r, "laptop", "other");
    assert_eq!(
        r.engine.stats().sessions.agents,
        2,
        "the second key's main and agent fill the router's cap"
    );
    r.event(json!({"event": "agent_start", "agent_id": "w1"}))
        .await
        .expect("the router's cap bounds no agent of a session with no slot");
}

/// The rig's session took its slots and ended, so its released main sits under the router's cap and frees no room of
/// the key's agent bound, which the second session's main and agent fill.
#[tokio::test]
async fn a_registration_reads_agent_limit_where_agents_with_no_slot_fill_the_keys_bound_beside_an_ended_session_that_took_its_slots(
) {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_agents: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    first_request(&r, "desktop", "session");
    r.event(session_end("session")).await.unwrap();
    r.event(session_start("b")).await.unwrap();
    r.event(json!({"event": "agent_start", "session_id": "b", "agent_id": "w1"}))
        .await
        .unwrap();
    assert_eq!(
        r.event(session_start("c")).await.unwrap_err(),
        refusal("agent_limit", 429)
    );
}

#[tokio::test]
async fn of_two_ended_sessions_a_registration_that_needs_one_removes_the_one_that_ended_first() {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 3,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.event(session_start("a")).await.unwrap();
    r.event(session_start("b")).await.unwrap();
    r.event(session_end("b")).await.unwrap();
    r.advance(1_000);
    r.event(session_end("a")).await.unwrap();
    r.event(session_start("c"))
        .await
        .expect("one ended session leaves for the registration");
    assert_eq!(
        (
            r.event(json!({"event": "heartbeat", "session_id": "b"}))
                .await
                .unwrap_err(),
            r.event(json!({"event": "heartbeat", "session_id": "a"}))
                .await
                .unwrap_err(),
        ),
        (
            refusal("unknown_instance", 409),
            refusal("instance_ended", 409)
        ),
        "b ended first and left, and a stays as an ended session"
    );
}

/// The rig's session has sent nothing, so its main and its agent count against the key's agent bound until the session
/// leaves, its end included.
#[tokio::test]
async fn a_registration_fits_where_an_ended_session_that_never_took_its_slots_leaves_with_its_agents(
) {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_agents: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.event(json!({"event": "agent_start", "agent_id": "w1"}))
        .await
        .unwrap();
    r.event(session_end("session")).await.unwrap();
    r.event(session_start("b"))
        .await
        .expect("the ended session leaves with its two agents");
}

fn refusal(code: &str, status: u16) -> Refused {
    Refused {
        code: code.into(),
        instance_id: None,
        request_generation: None,
        status,
    }
}

#[tokio::test]
async fn registration_sequences_and_generations_follow_the_protocol() {
    let mut r = rig(RigSpec::default()).await;
    // A same-instance re-registration with a higher sequence renews the lease and keeps agent state.
    r.event(json!({"event": "agent_start", "agent_id": "worker"}))
        .await
        .unwrap();
    r.state("worker", "parked").await;
    r.advance(1_000);
    let renewed = r.event(json!({"event": "session_start"})).await.unwrap();
    assert_eq!(renewed.lease_expires_ms, r.now() + r.lease_ms());
    let worker = renewed
        .agents
        .iter()
        .flatten()
        .find(|a| a.agent_id == "worker")
        .expect("the registration answers the worker");
    let answered = serde_json::to_value(worker).unwrap();
    assert_eq!(
        (
            worker.state,
            &answered["park_kind"],
            &answered["deadline"],
            &answered["wake_at"]
        ),
        (
            AgentState::Parked,
            &serde_json::json!("background"),
            &serde_json::Value::Null,
            &serde_json::Value::Null
        ),
        "{answered}"
    );
    // The lease renews on a heartbeat or a same-instance session_start only; an event about an agent
    // leaves the companion's own lease alone.
    r.advance(1_000);
    let untouched = r
        .report(json!({"event": "activity", "agent_id": "worker", "kind": "prompt"}))
        .await
        .unwrap();
    assert_eq!(untouched.lease_expires_ms, renewed.lease_expires_ms);
    let reheartbeat = r.event(json!({"event": "heartbeat"})).await.unwrap();
    assert_eq!(reheartbeat.lease_expires_ms, r.now() + r.lease_ms());
    // Agents: a restart of a released agent needs the generation its release named.
    r.state("worker", "released").await;
    let generation = r.request_generation("worker");
    assert_eq!(
        r.event(json!({"event": "agent_start", "agent_id": "worker"}))
            .await
            .unwrap_err(),
        refusal("agent_exists", 409),
        "a restart without the generation"
    );
    let restarted = r
        .event(json!({
            "event": "agent_start",
            "agent_id": "worker",
            "request_generation": generation
        }))
        .await
        .unwrap();
    // Busy under `AwaitingRequest`, which the session view words `registered`.
    assert_eq!(
        (restarted.agent_id.as_deref(), r.lifecycle("worker")),
        (Some("worker"), Some(Lifecycle::Registered))
    );
    // The failed start did not advance the sequence: the next accepted one is one past the last accepted.
    assert_eq!(restarted.sequence, r.sequence);
    // session_end releases every agent and ends the instance; anything after it is refused.
    r.event(json!({"event": "session_end"})).await.unwrap();
    assert_eq!(
        (
            r.engine.sessions()[0].companion,
            r.engine.sessions()[0].agents
        ),
        (CompanionState::None, 2)
    );
    assert!(["main", "worker"]
        .iter()
        .all(|id| r.lifecycle(id) == Some(Lifecycle::Released)));
    assert_eq!(
        r.event(json!({"event": "heartbeat"})).await.unwrap_err(),
        refusal("instance_ended", 409)
    );
    // A replacement that names the ended instance takes over with a fresh main agent.
    let replaced = r
        .post(
            KEY,
            json!({
                "event": "session_start",
                "session_id": "session",
                "instance_id": "next",
                "sequence": 1,
                "previous_instance_id": "instance"
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        (
            replaced.instance_id.as_str(),
            replaced.request_generation,
            r.engine.sessions()[0].agents
        ),
        ("next", 0, 1)
    );
}

#[tokio::test]
async fn sessions_are_scoped_to_the_key_and_bounded_process_wide() {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 2,
            max_agents: 3,
        },
        ..RigSpec::default()
    })
    .await;
    // The same session id under another key is another session: neither key sees the other's.
    let laptop_secret = r.add_key("laptop").await;
    let laptop = r
        .event_as(
            &laptop_secret,
            json!({
                "event": "session_start",
                "session_id": "session",
                "instance_id": "elsewhere"
            }),
        )
        .await
        .unwrap();
    assert_eq!(laptop.instance_id, "elsewhere");
    first_request(&r, "desktop", "session");
    first_request(&r, "laptop", "session");
    assert_eq!(
        r.engine
            .sessions()
            .iter()
            .map(|s| (s.key_id.as_str(), s.session_id.as_str()))
            .collect::<Vec<_>>(),
        [("desktop", "session"), ("laptop", "session")]
    );
    assert_eq!(
        r.post(
            KEY,
            json!({
                "event": "session_start",
                "session_id": "third",
                "instance_id": "i3",
                "sequence": 1
            })
        )
        .await
        .unwrap_err(),
        refusal("session_limit", 429)
    );
    r.event(json!({"event": "agent_start", "agent_id": "w1"}))
        .await
        .unwrap();
    assert_eq!(
        r.event(json!({"event": "agent_start", "agent_id": "w2"}))
            .await
            .unwrap_err(),
        refusal("agent_limit", 429),
        "three agents across two sessions"
    );
    assert_eq!(r.engine.stats().sessions.entries, 2);
    assert_eq!(r.engine.stats().sessions.agents, 3);
}

#[tokio::test]
async fn a_request_of_a_later_generation_arms_nothing_on_the_previous_holders_session() {
    let r = rig(RigSpec::default()).await;
    let before = r.lifecycle("main");
    let mut observed = r.observed("r1", "main", BODY);
    if let phoebis_bus::Event::RequestObserved(request) = &mut observed {
        request.key_generation += 1;
    }
    r.engine.observe(observed);
    assert!(
        recipe_agents(&r.engine, "desktop", "session").is_empty(),
        "a key id created again finds the previous holder's session, and arms nothing on it"
    );
    assert_eq!(
        (r.engine.stats().warming.retained_bytes, r.lifecycle("main")),
        (0, before),
        "and leaves the agent it names exactly as it was"
    );
    // Busy under `AwaitingRequest`, which the session view words `registered`.
    assert_eq!(before, Some(Lifecycle::Registered));
}

#[tokio::test]
async fn a_lapsed_lease_marks_the_session_unattended_and_a_same_instance_start_re_adopts_it() {
    let mut r = rig(RigSpec::default()).await;
    r.observe("main").await;
    let armed = r.engine.recipes();
    let reason = r.view("main").cause;
    assert_eq!(
        (armed.len(), armed[0].state, armed[0].cause),
        (1, RecipeState::Retained, Reason::Scheduled)
    );
    r.advance(90_000);
    r.engine.expire();
    assert_eq!(
        r.engine.sessions()[0].companion,
        CompanionState::Silent,
        "the lapse leaves the session unattended, and the mod re-registers"
    );
    // A silent companion says nothing about the recipe: the views keep reading the reason the recipe's own last
    // probe left. Main's word turns `unknown`, since nothing reports its state any more.
    assert_eq!(r.view("main").cause, reason);
    assert_eq!(
        serde_json::to_value(r.engine.recipes()).unwrap(),
        serde_json::to_value(vec![RecipeView {
            agent_state: Lifecycle::Unknown,
            ..armed.into_iter().next().unwrap()
        }])
        .unwrap()
    );
    assert_eq!(
        r.event(json!({"event": "heartbeat"})).await.unwrap_err(),
        refusal("instance_ended", 409)
    );
    let again = r.event(json!({"event": "session_start"})).await.unwrap();
    assert_eq!(again.instance_id, "instance");
    assert_eq!(
        r.engine.sessions()[0].companion,
        CompanionState::Reporting,
        "the same instance re-adopted the session"
    );
}

#[tokio::test]
async fn a_released_subagent_reaches_the_router_so_its_pin_leaves_the_next_round() {
    use phoebis_routing::{
        burn_average_ms, Report, RouterEvent, UtilizationSample, WindowReading, WindowSource,
        FIVE_HOUR,
    };
    let mut r = rig(RigSpec {
        accounts: vec![oauth("a", "sk-ant-oat01-AAAA", 0)],
        tier: Some("default_claude_max_20x"),
        ..RigSpec::default()
    })
    .await;
    let pool = r.h.store.pool("main").unwrap().expect("the rig's pool");
    // Two burn averages on, so the window's stamp below stands past the trigger's wait at the round.
    let since = r.now();
    r.advance_attended(2 * burn_average_ms(&pool)).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("sub").await;
    r.state("sub", "released").await;
    r.h.router
        .report(Report::Sample {
            account_id: "a".into(),
            sample: UtilizationSample::default().with(
                FIVE_HOUR,
                WindowReading {
                    utilization: 0.99,
                    reset: None,
                    observed_at: r.now(),
                    source: WindowSource::Poll,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    r.h.router.samples().await.unwrap();
    r.h.router
        .stamp_projection_over("main", "a", FIVE_HOUR, since, None)
        .await;
    let mut events = r.h.router.subscribe_events();
    r.observe("main").await;
    let seen = relay_common::router_events_until(&mut events, |event| {
        matches!(event, RouterEvent::SheddingRound { .. })
    })
    .await;
    let Some(RouterEvent::SheddingRound { round, .. }) = seen.last() else {
        unreachable!("the wait ends on the round");
    };
    assert_eq!(
        round
            .pins
            .iter()
            .find(|p| p.agent_id == "sub")
            .map(|p| p.skip),
        Some(Some("ended")),
        "the release reached the router as the agent's end: {round:?}"
    );
}

/// The rig of a round on one Max account, with the instant from which the case stands the account's window over its
/// ceiling: two burn averages back, so the stamp stands past the trigger's wait at the round.
async fn rig_for_a_round() -> (Rig, i64) {
    let mut r = rig(RigSpec {
        accounts: vec![oauth("a", "sk-ant-oat01-AAAA", 0)],
        tier: Some("default_claude_max_20x"),
        ..RigSpec::default()
    })
    .await;
    let pool = r.h.store.pool("main").unwrap().expect("the rig's pool");
    let since = r.now();
    r.advance_attended(2 * phoebis_routing::burn_average_ms(&pool))
        .await;
    (r, since)
}

/// The round that a request of `agent` runs once the account's five-hour window reads 0.99 and stands over its ceiling
/// since `since`. The request clears its own agent's end, so `agent` is one whose pin the case does not read.
async fn next_round(r: &mut Rig, since: i64, agent: &str) -> Box<phoebis_routing::ShedRoundFacts> {
    use phoebis_routing::{
        Report, RouterEvent, UtilizationSample, WindowReading, WindowSource, FIVE_HOUR,
    };
    r.h.router
        .report(Report::Sample {
            account_id: "a".into(),
            sample: UtilizationSample::default().with(
                FIVE_HOUR,
                WindowReading {
                    utilization: 0.99,
                    reset: None,
                    observed_at: r.now(),
                    source: WindowSource::Poll,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    r.h.router.samples().await.unwrap();
    r.h.router
        .stamp_projection_over("main", "a", FIVE_HOUR, since, None)
        .await;
    let mut events = r.h.router.subscribe_events();
    r.observe(agent).await;
    let seen = relay_common::router_events_until(&mut events, |event| {
        matches!(event, RouterEvent::SheddingRound { .. })
    })
    .await;
    let Some(RouterEvent::SheddingRound { round, .. }) = seen.last() else {
        unreachable!("the wait ends on the round");
    };
    round.clone()
}

/// The skip word under which `round` lists the pin of `agent`, `None` for an agent it does not list.
fn skip_of(round: &phoebis_routing::ShedRoundFacts, agent: &str) -> Option<Option<&'static str>> {
    round
        .pins
        .iter()
        .find(|p| p.agent_id == agent)
        .map(|p| p.skip)
}

#[tokio::test]
async fn a_sessions_end_reaches_the_router_so_the_pins_of_each_of_its_agents_leave_the_next_round()
{
    let (mut r, since) = rig_for_a_round().await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("sub").await;
    // A third agent's pin runs the round, since the request of main or of the subagent would clear its own end.
    r.observe("other").await;
    r.event(session_end("session")).await.unwrap();
    let round = next_round(&mut r, since, "other").await;
    assert_eq!(
        (skip_of(&round, "main"), skip_of(&round, "sub")),
        (Some(Some("ended")), Some(Some("ended"))),
        "the end reached the router for each agent of the session: {round:?}"
    );
}

#[tokio::test]
async fn a_takeover_of_a_silent_instance_reaches_the_router_so_its_subagents_pin_leaves_the_next_round(
) {
    let (mut r, since) = rig_for_a_round().await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("sub").await;
    r.advance(r.lease_ms() + 1_000);
    r.event(session_start_as("session", "next", Some("instance")))
        .await
        .unwrap();
    // Main of the instance that took the session over returns with the request that runs the round.
    let round = next_round(&mut r, since, "main").await;
    assert_eq!(
        skip_of(&round, "sub"),
        Some(Some("ended")),
        "the takeover reached the router as the subagent's end: {round:?}"
    );
}

#[tokio::test]
async fn a_state_report_behind_an_ordinary_turn_is_acknowledged_under_the_generation_the_prompt_was(
) {
    let mut r = rig(RigSpec::default()).await;
    let prompted = r
        .report(json!({"event": "activity", "agent_id": "main", "kind": "prompt"}))
        .await
        .unwrap();
    r.observe("main").await;
    // Through `event`, which sends the report once, since `report` would send it again under a refusal's generation.
    let idle = r
        .event(json!({
            "event": "state",
            "agent_id": "main",
            "state": "idle",
            "request_generation": prompted.request_generation
        }))
        .await;
    assert_eq!(
        idle.map(|ack| ack.request_generation)
            .map_err(|refusal| refusal.code),
        Ok(prompted.request_generation),
        "the turn's own request moves no generation that a report meets"
    );
}

/// An answer of the events route as a case compares it: the status, the headers and the body less its `request_id`,
/// since each answer carries the id of its own request.
async fn without_request_id(
    answer: axum::response::Response,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let (parts, body) = answer.into_parts();
    let mut body: serde_json::Value =
        serde_json::from_slice(&body.collect().await.unwrap().to_bytes()).unwrap();
    body.as_object_mut().unwrap().remove("request_id");
    (parts.status, parts.headers, body)
}

#[tokio::test]
async fn a_session_start_under_an_earlier_generation_of_its_key_gets_the_relays_401_and_leaves_the_recipe(
) {
    let mut r = rig(RigSpec::default()).await;
    let start = json!({
        "protocol": 1,
        "event": "session_start",
        "session_id": "session",
        "instance_id": "instance",
        "sequence": 2,
        "cache_warming": true,
        "reported_facts": ["agents", "project", "title"]
    });
    let post = |secret: &str, body: axum::body::Body| {
        Request::builder()
            .method("POST")
            .uri(EVENTS_PATH)
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {secret}"))
            .body(body)
            .unwrap()
    };
    // The earlier holder's start is authenticated under the key's first generation and then waits at its body's read,
    // so it reaches the engine's lock behind everything below, as a start that raced the key's second creation does.
    let (body, mut writer, first_read) = held_body();
    let held = tokio::spawn(events_router(r.engine.clone()).oneshot(post(KEY, body)));
    first_read.await.unwrap();
    // The operator deletes the key and creates it again, and the router reloads behind the creation, since the route
    // reads the key off the router's snapshot.
    const LATER_SECRET: &str = "phoebis-later-holder";
    let mut key = r.h.store.api_key("desktop").unwrap().unwrap();
    r.h.store.delete_api_key("desktop", "test").unwrap();
    key.secret_digest = r.h.store.api_key_digest(LATER_SECRET).to_vec();
    key.prefix = phoebis_store::key_prefix(LATER_SECRET);
    r.h.store.insert_api_key(&key, "test").unwrap();
    r.h.router.reload().await.unwrap();
    r.event_as(
        LATER_SECRET,
        json!({
            "event": "session_start",
            "session_id": "session",
            "instance_id": "later"
        }),
    )
    .await
    .unwrap();
    // Under the later secret, since the relay refuses the earlier one by now and the engine arms nothing on a request
    // of another generation than the session's.
    let mut request = relay_common::request_from_fixture(
        phoebis_profile::fixtures::inference_head(phoebis_profile::fixtures::FixtureKind::ApiKey),
        BODY.as_bytes(),
        LATER_SECRET,
    );
    relay_common::set_header(&mut request, "x-claude-code-session-id", "session");
    relay_common::set_header(&mut request, "x-claude-code-agent-id", "main");
    relay_common::set_header(&mut request, "anthropic-beta", "test-beta");
    let answer = r.h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(answer.status(), 200);
    let id = relay_common::outcome(&answer).request_id;
    let _ = answer.into_body().collect().await.unwrap();
    r.pump(Some(&id)).await;

    writer
        .write_all(&serde_json::to_vec(&start).unwrap())
        .await
        .unwrap();
    drop(writer);
    let refused = held.await.unwrap().unwrap();
    // The earlier secret is one the registry no longer holds, so the route's refusal of it at the key's check is the
    // relay's answer for such a secret.
    let unknown = events_router(r.engine.clone())
        .oneshot(post(
            KEY,
            axum::body::Body::from(serde_json::to_vec(&start).unwrap()),
        ))
        .await
        .unwrap();
    assert_eq!(
        without_request_id(refused).await,
        without_request_id(unknown).await,
        "the start of the earlier generation gets the relay's 401 for a secret the registry does not hold"
    );
    assert_eq!(
        view_of(&r.engine, "session", "main").map(|view| view.state),
        Some(RecipeState::Retained),
        "the refused start leaves the present holder's recipe"
    );
}

/// The routing log's rows of `kind`, oldest first, as the ledger's reader of the log answers them.
async fn logged(r: &Rig, kind: &str) -> Vec<RoutingLogRow> {
    let filter = RoutingLogFilter {
        from: 0,
        to: i64::MAX,
        kinds: Some(LogKinds::parse(&[kind.to_string()]).unwrap()),
        ..RoutingLogFilter::default()
    };
    r.db.read(move |conn| list_routing_log(conn, &filter, Direction::Asc, None, 200))
        .await
        .unwrap()
        .rows
}

/// The routing log's registration events, each as its instant, its three columns and its detail. A report hands its
/// event to the ledger writer's channel and the writer lands it later, so the read waits for a record of the case's own
/// sent behind the reports: the writer lands its channel in order, so each event that a report wrote stands by then.
async fn registrations(r: &Rig) -> serde_json::Value {
    r.ledger
        .record_request(phoebis_ledger::plan_ended(
            "barrier",
            r.now(),
            "profile",
            &json!({}),
        ))
        .await;
    settled(
        r,
        |r| async move { !logged(r, "plan_ended").await.is_empty() },
    )
    .await;
    logged(r, "agent_registered")
        .await
        .into_iter()
        .map(|row| {
            let RoutingLogRow::Event(event) = row else {
                unreachable!("the read names an event kind alone");
            };
            json!({
                "agent_id": event.agent_id,
                "at": event.at,
                "detail": event.detail,
                "key_id": event.key_id,
                "session_id": event.session_id,
            })
        })
        .collect()
}

#[tokio::test]
async fn an_agents_first_report_writes_one_registration_event_and_its_second_report_writes_none() {
    let mut r = rig(RigSpec::default()).await;
    r.advance(1_000);
    r.event(json!({"event": "agent_start", "agent_id": "worker"}))
        .await
        .unwrap();
    r.state("worker", "idle").await;
    assert_eq!(
        registrations(&r).await,
        json!([
            {
                "agent_id": "main",
                "at": NOW,
                "detail": {
                    "agent_id": "main",
                    "event": "session_start",
                    "key_id": "desktop",
                    "session_id": "session"
                },
                "key_id": "desktop",
                "session_id": "session"
            },
            {
                "agent_id": "worker",
                "at": NOW + 1_000,
                "detail": {
                    "agent_id": "worker",
                    "event": "agent_start",
                    "key_id": "desktop",
                    "session_id": "session"
                },
                "key_id": "desktop",
                "session_id": "session"
            }
        ]),
        "the rig's registration and the agent start write one event each, and the state report none"
    );
}

#[tokio::test]
async fn a_revival_that_registers_main_anew_writes_mains_registration_event_again() {
    let mut r = rig(RigSpec::default()).await;
    r.event(session_end("session")).await.unwrap();
    // The tick drops main's record one cache TTL after the end, so the same instance's start creates it anew.
    r.advance(3_600_000);
    r.step().await;
    r.reregister().await;
    assert_eq!(
        registrations(&r).await,
        json!([
            {
                "agent_id": "main",
                "at": NOW,
                "detail": {
                    "agent_id": "main",
                    "event": "session_start",
                    "key_id": "desktop",
                    "session_id": "session"
                },
                "key_id": "desktop",
                "session_id": "session"
            },
            {
                "agent_id": "main",
                "at": NOW + 3_600_000,
                "detail": {
                    "agent_id": "main",
                    "event": "session_start",
                    "key_id": "desktop",
                    "session_id": "session"
                },
                "key_id": "desktop",
                "session_id": "session"
            }
        ]),
        "the revival writes main's registration as the first start did"
    );
}

/// A slow-down period that starts at `at` on the main agent's pin of `session` under the harness key.
fn slow_down_started(session: &str, at: i64) -> PinAction {
    PinAction {
        key_id: "desktop".into(),
        session_id: session.into(),
        at,
        kind: PinActionKind::HoldStarted {
            reason: HoldReason::SlowDown,
            window: "five_hour".into(),
            until: None,
        },
    }
}

/// The action lies a minute behind the engine's clock, so a number taken from that clock reads wrong.
#[tokio::test]
async fn each_acknowledgment_carries_the_action_sequence() {
    let mut r = rig(RigSpec::default()).await;
    let started = r.event(session_start_as("s", "i1", None)).await.unwrap();
    let beat = r
        .event(json!({"event": "heartbeat", "session_id": "s"}))
        .await
        .unwrap();
    assert_eq!(
        (started.action_sequence, beat.action_sequence),
        (0, 0),
        "a session starts with no action"
    );
    let t = NOW - MINUTE;
    r.announce(vec![slow_down_started("s", t)]).await;
    let beat = r
        .event(json!({"event": "heartbeat", "session_id": "s"}))
        .await
        .unwrap();
    let readopted = r.event(session_start_as("s", "i1", None)).await.unwrap();
    assert_eq!(
        (beat.action_sequence, readopted.action_sequence),
        (t as u64, t as u64),
        "the instance's own session keeps its actions across its second start"
    );
    let replaced = r
        .event(session_start_as("s", "i2", Some("i1")))
        .await
        .unwrap();
    assert_eq!(
        replaced.action_sequence, 0,
        "a replacement ends the replaced instance's session and its actions with it"
    );
}

/// Each session with no companion produces actions, which reach the engine under a session id that no report
/// registered.
#[tokio::test]
async fn an_action_of_a_session_the_engine_does_not_hold_is_dropped() {
    let mut r = rig(RigSpec::default()).await;
    r.announce(vec![slow_down_started("unregistered", NOW)])
        .await;
    let beat = r.event(json!({"event": "heartbeat"})).await.unwrap();
    assert_eq!(
        beat.action_sequence, 0,
        "the key's registered session keeps no action of another session"
    );
}

/// The session's facts as a `session_facts` report through the events route leaves them on a rig of their own, read
/// from the stored rows behind an awaited save, since the route's answer carries no fact. A set whose every member is
/// absent leaves no stored row, so it reads as the default set.
async fn kept(fields: serde_json::Value) -> SessionFacts {
    let mut r = rig(RigSpec::default()).await;
    let mut body = serde_json::json!({"event": "session_facts"});
    body.as_object_mut()
        .unwrap()
        .extend(fields.as_object().unwrap().clone());
    if let Err(refused) = r.event(body).await {
        panic!("the report is taken, not refused as {}", refused.code);
    }
    r.engine.flush_persisted().await;
    let session = phoebis_store::SessionRowKey {
        key_id: "desktop".to_string(),
        key_generation: r.generation("desktop"),
        session_id: "session".to_string(),
    };
    r.engine
        .stored_facts(vec![session.clone()])
        .await
        .remove(&session)
        .unwrap_or_default()
        .session
}

#[tokio::test]
async fn a_title_is_cut_at_a_character_boundary() {
    let title = format!("{}é", "a".repeat(255));
    assert_eq!(
        kept(serde_json::json!({ "title": title })).await.title(),
        Some("a".repeat(255).as_str())
    );
}

#[tokio::test]
async fn a_title_loses_its_control_and_format_characters() {
    assert_eq!(
        kept(serde_json::json!({ "title": "fix\u{1b}[31m\u{202e}the\n\tcart" }))
            .await
            .title(),
        Some("fix[31mthe cart")
    );
}

#[tokio::test]
async fn a_path_over_its_cap_is_absent() {
    let whole = format!("/{}", "p".repeat(1_023));
    assert_eq!(
        kept(serde_json::json!({ "project": whole }))
            .await
            .project(),
        Some(whole.as_str()),
        "a path of 1,024 bytes is kept"
    );
    let over = format!("/{}", "p".repeat(1_024));
    assert_eq!(
        kept(serde_json::json!({ "project": over })).await.project(),
        None,
        "a path of 1,025 bytes would name another directory if cut"
    );
}

#[tokio::test]
async fn a_remote_is_reduced_to_host_and_path() {
    let long_raw = format!(
        "https://git.example/acme/storefront.git?{}",
        "x".repeat(1_000)
    );
    let long_reduced = format!("git.example/{}", "p".repeat(1_013));
    let rows: [(&str, Option<&str>); 34] = [
        (
            "https://user:token@Git.Example/acme/storefront.git?x=1#f",
            Some("git.example/acme/storefront"),
        ),
        (
            "git@git.example:acme/storefront.git",
            Some("git.example/acme/storefront"),
        ),
        (
            "ssh://git@git.example:2222/acme/storefront/",
            Some("git.example/acme/storefront"),
        ),
        (
            "git.example/acme/storefront",
            Some("git.example/acme/storefront"),
        ),
        ("file:///srv/git/storefront.git", None),
        ("/srv/git/storefront.git", None),
        ("C:\\work\\storefront", None),
        ("https://user:pa/ss@git.example/acme/storefront.git", None),
        (
            "ssh://git@[2001:db8::1]:2222/acme/storefront.git",
            Some("[2001:db8::1]/acme/storefront"),
        ),
        ("https://to/ken?x@git.example/acme/storefront.git", None),
        (
            "https://user:8080/pa#ss@git.example/acme/storefront.git",
            None,
        ),
        ("user:pa/ss?x@git.example:acme/storefront.git", None),
        ("file://localhost/srv/git/notes.git", None),
        (
            "https://git.example/acme/tools.git.git",
            Some("git.example/acme/tools.git"),
        ),
        (
            "git.example/acme/tools.git",
            Some("git.example/acme/tools.git"),
        ),
        (long_raw.as_str(), Some("git.example/acme/storefront")),
        ("https://git.example:abc/acme/storefront.git", None),
        (
            "[2001:db8::1]/acme/storefront",
            Some("[2001:db8::1]/acme/storefront"),
        ),
        (long_reduced.as_str(), None),
        ("C:/work/storefront", None),
        ("ssh://git@[2001:db8::1:2222/acme/storefront.git", None),
        (
            "https://Git.\u{c9}xample/acme/storefront.git",
            Some("git.\u{c9}xample/acme/storefront"),
        ),
        (
            "https://git.example/acme/storefront.git#f",
            Some("git.example/acme/storefront"),
        ),
        (
            "git@git.example:Acme/Storefront.git",
            Some("git.example/Acme/Storefront"),
        ),
        (
            "git.example/Acme/Storefront",
            Some("git.example/Acme/Storefront"),
        ),
        ("https://git.example/acme/store front.git", None),
        ("https://git.example/acme\\storefront.git", None),
        ("../repos/storefront", None),
        ("~/repos/storefront", None),
        (
            "git@git.example:acme/storefront.git?next=https://git.example/acme/notes",
            None,
        ),
        ("C://work/storefront.git", None),
        ("gcrypt::/srv/git/storefront.git", None),
        ("https://git.example/acme/storefront\u{a0}.git", None),
        ("https://\u{a0}git.example/acme/storefront.git", None),
    ];
    let mut wrong: Vec<String> = Vec::new();
    for (remote, want) in &rows {
        let facts = kept(serde_json::json!({ "repository": remote })).await;
        if facts.repository() != *want {
            wrong.push(format!(
                "{remote}: got {:?}, want {want:?}",
                facts.repository()
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn a_title_of_control_characters_alone_is_absent() {
    assert_eq!(
        kept(serde_json::json!({ "title": "\u{1b}\u{202e}\u{200b}\n" }))
            .await
            .title(),
        None
    );
}
