//! The engine's state across a restart: a flush writes the sessions, the agents with their recipes and the idle-age
//! counters to the registry, and a second engine over the same registry reads them back silent, within the limits it
//! starts under. The shutdown quiesces before its save, and the saves never overlap.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use fake_upstream::Respond;
use phoebis_bus::{Event as BusEvent, Outcome, Usage};
use phoebis_ledger::{hour_of, read_rollups, KeepaliveDelta, Record, RollupSelect};
use phoebis_session_engine::{
    CompanionState, Engine, Guard, KeepaliveLimits, KeepalivePolicy, KeepaliveTiming, Lifecycle,
    ParkKind, Reason, RecipeState, SessionCaps, LEASE_MS,
};
use phoebis_store::engine_state::BodyWrite;
use phoebis_store::{
    CompanionSessionRow, EngineBatch, FactsKind, IdleReturnsRow, KeepaliveAgentRow, SessionRowKey,
};
use serde_json::{json, Value};

const DAY: i64 = 86_400_000;

fn on_disk() -> RigSpec {
    RigSpec {
        on_disk: true,
        ..RigSpec::default()
    }
}

/// The rig's registry file, opened beside the store as an operator's `sqlite3` would open it. Its own busy wait is
/// short, so the test never sits behind the store's.
fn registry(r: &Rig) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(r.store_path.as_ref().expect("an on-disk rig")).unwrap();
    conn.busy_timeout(Duration::from_millis(200)).unwrap();
    conn
}

fn saved_sessions(r: &Rig) -> Vec<CompanionSessionRow> {
    r.h.store.load_engine_state().unwrap().sessions
}

/// The warming's rows of the saved agents, each beside its row of the session engine, so a count of the rows or a row
/// that left holds for both of an agent's rows.
fn saved_agents(r: &Rig) -> Vec<KeepaliveAgentRow> {
    let state = r.h.store.load_engine_state().unwrap();
    assert_eq!(
        state
            .agents
            .iter()
            .map(|row| (&row.session, &row.agent_id))
            .collect::<Vec<_>>(),
        state
            .warming_agents
            .iter()
            .map(|row| (&row.session, &row.agent_id))
            .collect::<Vec<_>>(),
        "each saved agent has its row of the session engine and its row of the warming"
    );
    state.warming_agents
}

/// One member of the saved payload of `agent` on `session`, from the row that holds it.
fn saved_field(r: &Rig, session: &str, agent: &str, field: &str) -> serde_json::Value {
    saved_of(&r.h.store, session, agent)
        .unwrap_or_else(|| panic!("no saved row for {session} {agent}"))[field]
        .clone()
}

/// The probes the registry holds unanswered for `agent` on `session`: the open chain's and those kept for the next
/// request, read off the saved payload as it stands, with no flush of its own.
fn saved_unanswered(r: &Rig, session: &str, agent: &str) -> usize {
    let payload = saved_of(&r.h.store, session, agent)
        .unwrap_or_else(|| panic!("no saved row for {session} {agent}"));
    payload["unanswered"].as_array().map_or(0, Vec::len)
        + payload["kept"].as_array().map_or(0, Vec::len)
}

/// The sealed body, its nonce and its size as the registry holds them for `agent` of the rig's session, read past the
/// store.
fn stored_body(r: &Rig, agent: &str) -> (Option<Vec<u8>>, Option<Vec<u8>>, i64) {
    registry(r)
        .query_row(
            "SELECT body_sealed, body_nonce, body_size FROM keepalive_agents \
             WHERE session_id = 'session' AND agent_id = ?1",
            [agent],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap()
}

fn heartbeat() -> Value {
    json!({"event": "heartbeat"})
}

/// A `parked` report of kind `background` with the command's deadline, for `Rig::report` to send under main's
/// generation.
fn parked_until(deadline: i64) -> Value {
    json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "background",
        "deadline": deadline
    })
}

/// One real request on `session` rather than the rig's own.
async fn observe_on(r: &mut Rig, session: &str, agent: &str) {
    let mut req = r.request(agent);
    relay_common::set_header(&mut req, "x-claude-code-session-id", session);
    let resp = r.h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let id = relay_common::outcome(&resp).request_id;
    let _ = resp.into_body().collect().await.unwrap();
    r.pump(Some(&id)).await;
}

/// A report filled as `Rig::event` fills it and posted under the harness key. It adopts nothing of the answer, so the
/// rig's instances and generations stay as the reports before it left them.
async fn report(r: &mut Rig, mut body: Value) -> Result<Acked, Refused> {
    r.sequence += 1;
    let fields = body
        .as_object_mut()
        .expect("a report's body is a JSON object");
    fields.insert("sequence".into(), r.sequence.into());
    let session_id = fields
        .entry("session_id")
        .or_insert("session".into())
        .as_str()
        .expect("a session id is a string")
        .to_string();
    if !fields.contains_key("instance_id") {
        fields.insert("instance_id".into(), r.instance_of(&session_id).into());
    }
    r.post(KEY, body).await
}

/// A `state` report for `agent` under the generation of the agent's last answer, which the caller holds current, so no
/// refused send runs beside the flushes it counts.
fn state_of(r: &Rig, agent: &str, state: &str) -> Value {
    let mut body = json!({
        "event": "state",
        "agent_id": agent,
        "state": state,
        "request_generation": r.request_generation(agent)
    });
    if state == "parked" {
        body["park_kind"] = "background".into();
    }
    body
}

/// Runs `work` to its end on a thread of its own. A save held in the store's busy wait keeps the store's connection,
/// and a runtime task that reads the store (the relay's catalog refresh does every few milliseconds) blocks the
/// worker it runs on behind it, so a flush or a shutdown left to the workers might never get to run while the test
/// holds the registry. The blocked worker can leave tokio's timer undriven too, so the test's own waits inside the hold
/// sleep on its thread's clock rather than on a tokio timer.
fn on_own_thread(
    work: impl std::future::Future<Output = ()> + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || runtime.block_on(work))
}

#[tokio::test]
async fn a_flush_writes_the_sessions_the_agents_and_the_recipes_and_a_restart_loads_them_silent() {
    let mut r = rig(on_disk()).await;
    // The day's counts and the presence ride the payload too: a probe and a credit just before a UTC midnight, then a
    // presence report just after it, so the day the counts are for is not the day of the agent's last activity.
    let start = DAY - 400_000;
    let now = r.now();
    r.advance(start - now);
    r.reregister().await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.advance_attended(40_000).await;
    r.observe("main").await;
    r.advance_attended(120_000).await;
    let presence = json!({"event": "activity", "agent_id": "main", "kind": "presence"});
    r.report(presence).await.unwrap();
    let seen = r.now();
    let deadline = r.now() + 2 * 3_600_000;
    r.report(parked_until(deadline)).await.unwrap();
    r.advance(MINUTE);
    let stats = r.engine.stats();
    r.engine.flush_persisted().await;
    assert_eq!(
        (saved_sessions(&r).len(), saved_agents(&r).len()),
        (1, 1),
        "the flush wrote the session and its agent"
    );
    let agents = saved_agents(&r);
    let main = &agents[0];
    let payload: serde_json::Value = serde_json::from_str(&main.payload).unwrap();
    let lifecycle: serde_json::Value =
        serde_json::from_str(&r.h.store.load_engine_state().unwrap().agents[0].payload).unwrap();
    assert_eq!(
        (
            lifecycle["state"].as_str(),
            lifecycle["park_kind"].as_str(),
            lifecycle["deadline"].as_i64(),
            lifecycle["park_began"].as_i64(),
        ),
        (
            Some("parked"),
            Some("background"),
            Some(deadline),
            Some(r.now() - MINUTE)
        )
    );
    assert_eq!(
        (
            payload["probes_today"].as_u64(),
            payload["credited_today"].as_u64(),
            payload["counters_day"].as_i64(),
            payload["last_probe_at"].as_i64(),
            lifecycle["last_presence_at"].as_i64(),
        ),
        (Some(1), Some(1), Some(0), Some(start + 270_000), Some(seen)),
        "the counts are the day before the last activity's"
    );
    assert!(main.body.as_ref().is_some_and(|body| !body.is_empty()));
    assert_eq!(
        (main.body_size, main.fast),
        (stats.warming.retained_bytes, false),
        "the recipe's size is the retained bytes"
    );

    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        serde_json::to_value(view_of(&second, "session", "main").unwrap()).unwrap(),
        serde_json::to_value(r.view("main")).unwrap(),
        "every field of the agent's view reads back as it stood"
    );
    assert_eq!(
        second.sessions()[0].presence_age_seconds,
        Some(60),
        "the presence a minute before the restart"
    );
    assert_eq!(
        second.stats().warming.retained_bytes,
        stats.warming.retained_bytes
    );
    assert_eq!(
        (
            second.stats().sessions.entries,
            second.stats().sessions.agents
        ),
        (1, 1)
    );
    assert_eq!(second.sessions()[0].companion, CompanionState::Silent);
}

#[tokio::test]
async fn a_heartbeat_after_the_restart_answers_instance_ended_and_the_same_instance_re_adopts_with_the_sequence_kept(
) {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.event(heartbeat()).await.unwrap();
    let sequence = r.sequence;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;

    assert_eq!(
        r.event(heartbeat()).await.unwrap_err().code,
        "instance_ended",
        "a silent session answers the mod's heartbeat as an ended instance"
    );
    let replayed = r
        .post(
            KEY,
            json!({
                "event": "session_start",
                "session_id": "session",
                "instance_id": "instance",
                "sequence": sequence
            }),
        )
        .await;
    assert_eq!(
        replayed.map(|ack| ack.sequence).map_err(|refusal| refusal.code),
        Err("stale_sequence".to_string()),
        "the restored session holds the saved sequence, so the same instance's start at it is stale"
    );
    let ack = r.reregister().await;
    assert_eq!(ack.sequence, sequence + 2, "the same instance re-adopts it");
    assert_eq!(r.engine.sessions()[0].companion, CompanionState::Reporting);
    let stale = r
        .post(
            KEY,
            json!({
                "event": "heartbeat",
                "session_id": "session",
                "instance_id": "instance",
                "sequence": sequence
            }),
        )
        .await;
    assert_eq!(
        stale.unwrap_err().code,
        "stale_sequence",
        "the sequence the save carried still fences a report the mod already sent"
    );
    r.event(heartbeat())
        .await
        .expect("the next sequence is accepted");
    assert_eq!(
        recipe_agents(&r.engine, "desktop", "session"),
        vec!["main".to_string()],
        "the recipe the mod's session left stays retained"
    );
}

#[tokio::test]
async fn an_agents_facts_report_leaves_its_saved_rows_instant_where_it_was() {
    let mut r = rig(RigSpec::default()).await;
    let generation = r
        .event(json!({"event": "agent_start", "agent_id": "a1"}))
        .await
        .unwrap()
        .request_generation;
    r.engine.flush_persisted().await;
    let started_at = r.now();
    r.advance(MINUTE);
    r.event(json!({
        "event": "agent_facts",
        "agent_id": "a1",
        "name": "quay-inspector",
        "request_generation": generation
    }))
    .await
    .unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_agents(&r)
            .into_iter()
            .find(|row| row.agent_id == "a1")
            .map(|row| row.updated_at),
        Some(started_at),
        "a facts report moves no member of the agent's row, so the instant that ranks the agents at a load stays"
    );
}

#[tokio::test]
async fn the_generations_survive_so_the_next_state_report_is_not_a_409() {
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("main").await;
    r.observe("sub").await;
    // The release and the restart move each agent's counter of its reports, and the requests move its fence of a late
    // result alone, so a save that wrote one counter in the other's place lists another value.
    for agent in ["main", "sub"] {
        r.state(agent, "released").await;
        let released = r.request_generation(agent);
        r.event(json!({"event": "agent_start", "agent_id": agent, "request_generation": released}))
            .await
            .unwrap();
    }
    let listed = r
        .reregister()
        .await
        .agents
        .expect("a registration lists the session's agents");
    let generation_of = |agent: &str| {
        listed
            .iter()
            .find(|a| a.agent_id == agent)
            .map(|a| a.request_generation)
            .unwrap_or_else(|| panic!("the registration lists {agent}"))
    };
    let generations = (generation_of("main"), generation_of("sub"));
    assert!(generations.0 > 0 && generations.1 > 0, "{generations:?}");
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;

    let ack = r.reregister().await;
    let acked: Vec<(String, u64)> = ack
        .agents
        .unwrap()
        .into_iter()
        .map(|agent| (agent.agent_id, agent.request_generation))
        .collect();
    assert_eq!(
        acked,
        vec![
            ("main".to_string(), generations.0),
            ("sub".to_string(), generations.1)
        ]
    );
    for (agent, generation) in [("main", generations.0), ("sub", generations.1)] {
        r.event(json!({
            "event": "state",
            "agent_id": agent,
            "state": "idle",
            "request_generation": generation
        }))
        .await
        .unwrap_or_else(|e| panic!("{agent} under its saved generation: {e:?}"));
    }
}

/// A row that 0.1.0 saved names the agent's generation and no counter of its reports, and the mod reports under the
/// generation that the last answer named.
#[tokio::test]
async fn an_agents_row_saved_without_the_reports_counter_loads_and_takes_a_report_under_its_generation(
) {
    let mut r = rig(on_disk()).await;
    r.engine.flush_persisted().await;
    let (sessions, mut agents) = (
        saved_sessions(&r),
        r.h.store.load_engine_state().unwrap().agents,
    );
    for row in agents.iter_mut().filter(|row| row.agent_id == "main") {
        let mut payload: Value = serde_json::from_str(&row.payload).unwrap();
        let fields = payload.as_object_mut().expect("the payload is an object");
        fields.remove("report_generation");
        fields.insert("generation".into(), 4.into());
        row.payload = payload.to_string();
    }
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            agents,
            ..EngineBatch::default()
        })
        .unwrap();
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.reregister().await;
    // Through `event`, since `report` takes the generation that the registration listed.
    let idle = r
        .event(json!({
            "event": "state",
            "agent_id": "main",
            "state": "idle",
            "request_generation": 4
        }))
        .await;
    assert_eq!(
        idle.map(|ack| ack.request_generation)
            .map_err(|refusal| refusal.code),
        Ok(4)
    );
}

#[tokio::test]
async fn an_ended_session_and_an_expired_recipe_are_dropped_at_the_load_under_expired_at_restart() {
    let mut r = rig(on_disk()).await;
    r.event(session_start("gone")).await.unwrap();
    r.event(session_end("gone")).await.unwrap();
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_sessions(&r).len(),
        2,
        "the ended session was saved too"
    );
    // The router is down past the entry's expiry.
    r.advance(400_000);
    let second = r.restart().await;
    second.load_persisted().await;

    assert_eq!(
        view_of(&second, "session", "main").map(|main| main.cause),
        Some(Reason::ExpiredAtRestart)
    );
    assert!(recipe_agents(&second, "desktop", "session").is_empty());
    assert_eq!(
        (
            second.stats().sessions.entries,
            second.stats().warming.retained_bytes
        ),
        (1, 0)
    );
    assert_eq!(
        saved_sessions(&r)
            .iter()
            .map(|s| s.session.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["session"],
        "the ended session's row is gone"
    );
    let agents = saved_agents(&r);
    assert_eq!(
        agents
            .iter()
            .map(|a| (a.session.session_id.as_str(), a.body.is_some(), a.body_size))
            .collect::<Vec<_>>(),
        vec![("session", false, 0)],
        "the ended session's agent is gone and the expired recipe's prompt with it"
    );
    assert_eq!(
        saved_field(&r, "session", "main", "reason"),
        "expired_at_restart"
    );
}

/// The next turn of the rig's conversation.
fn next_turn() -> String {
    BODY.replace(
        r#"{"role":"user","content":"hello"}]"#,
        r#"{"role":"user","content":"hello"},{"role":"assistant","content":"hi"},{"role":"user","content":"and then"}]"#,
    )
}

#[tokio::test]
async fn the_idle_age_counters_round_trip() {
    // Keepalive off, so no recipe is retained and the ticks probe nothing: the counters count all the same.
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy::default(),
        ..on_disk()
    })
    .await;
    let today = NOW / DAY;
    r.observe("main").await;
    r.state("main", "idle").await;
    r.advance_attended(6 * MINUTE).await;
    r.step().await;
    // The next turn of the same conversation, six minutes into the window.
    r.observe_with("main", &next_turn()).await;
    assert_eq!(
        r.engine.idle_returns_over(today * DAY, 1)["main"].buckets[..2]
            .iter()
            .map(|b| (b.reached, b.returned))
            .collect::<Vec<_>>(),
        vec![(1, 0), (1, 1)],
        "a window six minutes old reached the first two buckets and returned in the second"
    );
    // The window open from that return reaches its later buckets on the next UTC day.
    r.state("main", "idle").await;
    r.advance_attended(DAY).await;
    r.step().await;
    let counted = [today, today + 1].map(|day| day_counts(&r.engine, day));
    assert!(
        counted
            .iter()
            .all(|(reached, _)| reached.iter().any(|count| *count > 0)),
        "a day apiece: {counted:?}"
    );
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        [today, today + 1].map(|day| day_counts(&second, day)),
        counted
    );
}

/// Main's `reached` and `returned` on the UTC day `day`, through the overview's sum over that one day, which answers
/// zero buckets for a day main's pool holds no count on.
fn day_counts(engine: &Engine, day: i64) -> ([u64; 10], [u64; 10]) {
    engine
        .idle_returns_over(day * DAY, 1)
        .get("main")
        .map_or(([0; 10], [0; 10]), |counters| {
            (
                counters.buckets.map(|bucket| bucket.reached),
                counters.buckets.map(|bucket| bucket.returned),
            )
        })
}

/// The rows of each UTC day the registry holds.
fn saved_days(r: &Rig) -> BTreeSet<i64> {
    r.h.store
        .load_engine_state()
        .unwrap()
        .counters
        .into_iter()
        .map(|row| row.day)
        .collect()
}

/// A day of counters saved, then the roll at the next day's first tick, which drops it under a retention of one day and
/// leaves its purge the one change the next save carries. Answers the dropped day.
async fn the_only_day_rolled_off(r: &mut Rig) -> i64 {
    let today = NOW / DAY;
    r.observe("main").await;
    r.state("main", "idle").await;
    r.advance_attended(6 * MINUTE).await;
    r.step().await;
    r.observe_with("main", &next_turn()).await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_days(r), BTreeSet::from([today]));
    r.advance_attended(DAY).await;
    r.engine.flush_persisted().await;
    r.step().await;
    assert!(
        r.engine.idle_returns_over(r.now(), 1).is_empty(),
        "the roll dropped the only day"
    );
    today
}

/// `spec` under a retention of one day with keepalive off, so no recipe or probe adds a row the saves carry.
fn one_day_retained(spec: RigSpec) -> RigSpec {
    RigSpec {
        policy: KeepalivePolicy::default(),
        timing: KeepaliveTiming {
            idle_return_retention_days: 1,
            ..spec.timing
        },
        ..spec
    }
}

/// The save that carried the purge settles it, so a later flush with nothing changed saves nothing and leaves a row of
/// the dropped day the registry holds again.
#[tokio::test]
async fn a_flush_after_the_purge_landed_carries_it_no_more() {
    let mut r = rig(one_day_retained(RigSpec::default())).await;
    let dropped = the_only_day_rolled_off(&mut r).await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_days(&r),
        BTreeSet::new(),
        "the save carried the purge"
    );
    r.h.store
        .save_engine_state(&EngineBatch {
            counters: vec![IdleReturnsRow {
                pool_id: "main".into(),
                day: dropped,
                bucket: 0,
                reached: 1,
                returned: 0,
            }],
            ..EngineBatch::default()
        })
        .unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_days(&r),
        BTreeSet::from([dropped]),
        "a flush with nothing changed carries no purge"
    );
}

/// The tick a minute before midnight counts the open window's ninth bucket on the rig's day, and the save carries that
/// day with the window, so the return a restart later reads after midnight counts on it.
#[tokio::test]
async fn an_open_windows_bucket_day_round_trips() {
    let mut r = rig(RigSpec::default()).await;
    let today = NOW / DAY;
    r.observe("main").await;
    r.state("main", "idle").await;
    r.advance_attended((today + 1) * DAY - MINUTE - r.now())
        .await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "main", "idle_episode")["bucket_day"],
        today
    );
    let second = r.restart().await;
    second.load_persisted().await;
    r.advance(2 * MINUTE);
    let (static_hash, boundaries) = chain_of(BODY);
    second.observe(r.observed_with(
        "back",
        "main",
        None,
        Some(&static_hash),
        &[&boundaries[0], "next"],
        BODY.as_bytes(),
        "claude-sonnet-4-5",
    ));
    assert_eq!(day_counts(&second, today).1[8], 1, "the reach's day");
    assert_eq!(day_counts(&second, today + 1).1, [0; 10], "the closing day");
}

/// A saved open window whose row carries no day for its reached bucket loads, and its return, which raises no bucket,
/// counts nothing: the reach it would answer beside is held under no day.
#[tokio::test]
async fn a_return_of_a_window_loaded_without_its_buckets_day_counts_nothing() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.state("main", "idle").await;
    r.advance_attended(6 * MINUTE).await;
    r.step().await;
    r.engine.flush_persisted().await;
    let conn = registry(&r);
    let payload: String = conn
        .query_row(
            "SELECT payload FROM keepalive_agents WHERE agent_id = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    payload["idle_episode"]
        .as_object_mut()
        .unwrap()
        .remove("bucket_day");
    let rewritten = conn
        .execute(
            "UPDATE keepalive_agents SET payload = ?1 WHERE agent_id = 'main'",
            [payload.to_string()],
        )
        .unwrap();
    assert_eq!(rewritten, 1);
    let second = r.restart().await;
    second.load_persisted().await;
    let (static_hash, boundaries) = chain_of(BODY);
    second.observe(r.observed_with(
        "back",
        "main",
        None,
        Some(&static_hash),
        &[&boundaries[0], "next"],
        BODY.as_bytes(),
        "claude-sonnet-4-5",
    ));
    // The day's read and the wider sum beside it, so a return filed under another day fails too.
    let wider = second
        .idle_returns_over(r.now(), 30)
        .get("main")
        .map_or([0; 10], |counters| {
            counters.buckets.map(|bucket| bucket.returned)
        });
    let returned = (day_counts(&second, r.now() / DAY).1, wider);
    assert_eq!(returned, ([0; 10], [0; 10]), "no return counted");
}

/// Main's request on two messages, so its prefix holds a boundary before the last.
fn two_messages() -> String {
    BODY.replace(
        r#"{"role":"user","content":"hello"}]"#,
        r#"{"role":"user","content":"hello"},{"role":"user","content":"and then"}]"#,
    )
}

/// Main's request on three messages whose first carries the cache marker, so its prefix holds a marked boundary before
/// the last two.
fn marked_first_of_three() -> String {
    BODY.replace(
        r#"{"role":"user","content":"hello"}]"#,
        r#"{"role":"user","content":[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]},{"role":"user","content":"and then"},{"role":"user","content":"more"}]"#,
    )
}

/// The static hash and the message boundaries the relay reads off `body`.
fn chain_of(body: &str) -> (String, Vec<String>) {
    let chains = phoebis_relay::Chains::read(&serde_json::from_str(body).unwrap());
    (
        chains.static_hash().unwrap().to_string(),
        chains.message_boundaries.to_vec(),
    )
}

/// The rig's clock past the five-minute entry of main's recipe, so the next load discards it as lapsed and saves
/// main's row again from what it read.
fn lapse_while_down(r: &Rig) {
    r.advance(400_000);
}

#[tokio::test]
async fn the_anchor_pair_round_trips_in_the_last_prefix_and_the_open_windows_anchor() {
    let mut r = rig(on_disk()).await;
    r.observe_with("main", &marked_first_of_three()).await;
    r.state("main", "idle").await;
    let (_, boundaries) = chain_of(&marked_first_of_three());
    let pair = serde_json::json!(["", boundaries[2], boundaries[1]]);
    let marked = serde_json::json!(boundaries[0]);
    r.engine.flush_persisted().await;
    assert_eq!(saved_field(&r, "session", "main", "last_prefix"), pair);
    assert_eq!(
        saved_field(&r, "session", "main", "last_prefix_marked"),
        marked
    );
    let episode = saved_field(&r, "session", "main", "idle_episode");
    assert_eq!(
        (&episode["anchor"], &episode["anchor_marked"]),
        (&pair, &marked)
    );
    lapse_while_down(&r);
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "main", "reason"),
        "expired_at_restart",
        "the load saved main's row again"
    );
    assert_eq!(
        saved_field(&r, "session", "main", "last_prefix"),
        pair,
        "the loaded pair"
    );
    assert_eq!(
        saved_field(&r, "session", "main", "last_prefix_marked"),
        marked,
        "the loaded marked boundary"
    );
    let episode = saved_field(&r, "session", "main", "idle_episode");
    assert_eq!(
        (&episode["anchor"], &episode["anchor_marked"]),
        (&pair, &marked),
        "the loaded window's anchor"
    );
}

#[tokio::test]
async fn the_previous_prompt_round_trips() {
    let mut r = rig(on_disk()).await;
    // The standing answer reads 2,000 tokens from the cache and nothing else.
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "main", "last_prompt_tokens"),
        2_000
    );
    lapse_while_down(&r);
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "main", "reason"),
        "expired_at_restart",
        "the load saved main's row again"
    );
    assert_eq!(
        saved_field(&r, "session", "main", "last_prompt_tokens"),
        2_000
    );
}

/// A row saved with the static hash and the tail alone loads, its window judging a return on the tail, and saves
/// again with no boundary before the last.
#[tokio::test]
async fn a_row_saved_with_the_static_hash_and_tail_pair_loads_with_no_boundary_before_the_last() {
    let mut r = rig(on_disk()).await;
    r.observe_with("main", &two_messages()).await;
    r.state("main", "idle").await;
    r.engine.flush_persisted().await;
    let (static_hash, boundaries) = chain_of(&two_messages());
    let tail_pair = serde_json::json!([static_hash, boundaries[1]]);
    let conn = registry(&r);
    let payload: String = conn
        .query_row(
            "SELECT payload FROM keepalive_agents WHERE agent_id = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    payload["last_prefix"] = tail_pair.clone();
    payload["idle_episode"]["anchor"] = tail_pair.clone();
    let rewritten = conn
        .execute(
            "UPDATE keepalive_agents SET payload = ?1 WHERE agent_id = 'main'",
            [payload.to_string()],
        )
        .unwrap();
    assert_eq!(rewritten, 1);
    lapse_while_down(&r);
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        (
            second.stats().sessions.entries,
            second.stats().sessions.agents
        ),
        (1, 1)
    );
    assert_eq!(
        saved_field(&r, "session", "main", "reason"),
        "expired_at_restart",
        "the load saved main's row again"
    );
    for (field, saved) in [
        (
            "last_prefix",
            saved_field(&r, "session", "main", "last_prefix"),
        ),
        (
            "anchor",
            saved_field(&r, "session", "main", "idle_episode")["anchor"].clone(),
        ),
    ] {
        assert_eq!(
            (saved.get(0), saved.get(1)),
            (Some(&json!("")), tail_pair.get(1)),
            "{field}"
        );
        assert!(
            saved.get(2).is_none_or(serde_json::Value::is_null),
            "{field}: {saved}"
        );
    }
    second.observe(r.observed_with(
        "back",
        "main",
        None,
        Some(&static_hash),
        &[&boundaries[0], &boundaries[1], "next"],
        two_messages().as_bytes(),
        "claude-sonnet-4-5",
    ));
    assert_eq!(
        day_counts(&second, NOW / DAY).1[1],
        1,
        "the loaded window counts a return on its tail"
    );
}

/// A warming row that 0.1.0 saved carries the agent's count of probes and their summed usage, which this build does not
/// write. The load reads past both, so the agent keeps its recipe.
#[tokio::test]
async fn a_warming_row_saved_with_a_probe_count_and_usage_loads_with_its_recipe() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let held = r.engine.stats().warming.retained_bytes;
    let conn = registry(&r);
    let payload: String = conn
        .query_row(
            "SELECT payload FROM keepalive_agents WHERE agent_id = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let mut payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    payload["probes"] = 1.into();
    payload["usage"] = json!({
        "read": 2_000,
        "write": 0,
        "output": 0,
        "five_minutes": 0,
        "one_hour": 0,
        "input": 0,
        "speed": "standard"
    });
    let rewritten = conn
        .execute(
            "UPDATE keepalive_agents SET payload = ?1 WHERE agent_id = 'main'",
            [payload.to_string()],
        )
        .unwrap();
    assert_eq!(rewritten, 1);
    let second = r.restart().await;
    second.load_persisted().await;
    let main = view_of(&second, "session", "main")
        .map(|main| (main.cause, main.state, main.next_probe_at));
    let stats = second.stats();
    assert_eq!(
        (main, stats.sessions.agents, stats.warming.retained_bytes),
        (
            Some((
                Reason::Scheduled,
                RecipeState::Retained,
                Some(r.now() + 270_000)
            )),
            1,
            held
        )
    );
}

/// A session row that 0.1.0 saved carries its key, its session id and its lease, which this build does not write. The
/// load reads past the three, so the session comes back with its agent.
#[tokio::test]
async fn a_session_row_saved_with_its_key_its_session_id_and_its_lease_loads_at_a_restart() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let mut row = saved_sessions(&r).remove(0);
    let mut payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
    let fields = payload.as_object_mut().expect("the payload is an object");
    fields.insert("key_id".into(), "desktop".into());
    fields.insert("session_id".into(), "session".into());
    fields.insert("lease".into(), (r.now() + LEASE_MS).into());
    row.payload = payload.to_string();
    // The record version that 0.1.0 wrote.
    row.record_version = 3;
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions: vec![row],
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        (
            second.stats().sessions.entries,
            second.stats().sessions.agents
        ),
        (1, 1),
        "the restarted engine holds the session and its agent"
    );
}

/// A lapse closes main's idle window, and the save keeps the start it closed at as the floor that the next window's
/// start has to pass, so the registration after a restart opens no second window from the same start.
#[tokio::test]
async fn a_window_a_lapse_closed_ahead_of_a_restart_opens_no_second_time_behind_the_registration() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.state("main", "idle").await;
    r.advance_attended(6 * MINUTE).await;
    r.step().await;
    r.advance(r.lease_ms());
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.reregister().await;
    r.step().await;
    assert_eq!(
        day_counts(&r.engine, NOW / DAY).0,
        [1, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        "the one window reached its first two buckets ahead of the lapse"
    );
}

/// A prompt announces main's return, and the return's age is read at the prompt however late its request arrives, so
/// a restart between the two keeps the prompt's instant with the open window.
#[tokio::test]
async fn a_return_after_a_restart_counts_in_the_bucket_of_the_prompt_that_announced_it() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.state("main", "idle").await;
    r.advance_attended(6 * MINUTE).await;
    r.step().await;
    r.report(json!({"event": "activity", "agent_id": "main", "kind": "prompt"}))
        .await
        .unwrap();
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    r.advance(14 * MINUTE);
    let (static_hash, boundaries) = chain_of(BODY);
    second.observe(r.observed_with(
        "back",
        "main",
        None,
        Some(&static_hash),
        &[&boundaries[0], "next"],
        BODY.as_bytes(),
        "claude-sonnet-4-5",
    ));
    assert_eq!(
        day_counts(&second, NOW / DAY).1,
        [0, 1, 0, 0, 0, 0, 0, 0, 0, 0],
        "the prompt came 6 minutes into the window and the request 20 minutes in"
    );
}

#[tokio::test]
async fn a_body_that_cannot_be_opened_leaves_the_agent_without_a_recipe() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let damaged = registry(&r)
        .execute(
            "UPDATE keepalive_agents SET body_sealed = zeroblob(length(body_sealed)) WHERE agent_id = 'main'",
            [],
        )
        .unwrap();
    assert_eq!(damaged, 1);
    let second = r.restart().await;
    second.load_persisted().await;

    let main = view_of(&second, "session", "main").expect("the agent keeps its record");
    assert_eq!(main.cause, Reason::Reset);
    assert!(recipe_agents(&second, "desktop", "session").is_empty());
    assert_eq!(
        (
            second.stats().sessions.agents,
            second.stats().warming.retained_bytes
        ),
        (1, 0)
    );
    assert_eq!(
        saved_field(&r, "session", "main", "current"),
        serde_json::Value::Null
    );
    assert_eq!(
        stored_body(&r, "main"),
        (None, None, 0),
        "the blob that no longer opens leaves the registry with the load's rewrite"
    );
}

/// A flush that rewrites an agent whose recipe did not change since its last landed save leaves the sealed body and its
/// nonce as stored, and the body still opens.
#[tokio::test]
async fn a_flush_that_rewrites_an_agent_with_an_unchanged_recipe_leaves_its_sealed_body_as_stored()
{
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let sealed = stored_body(&r, "main");
    assert!(sealed.0.is_some() && sealed.1.is_some() && sealed.2 > 0);
    r.state("main", "idle").await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "main", "state"),
        "idle",
        "the flush rewrote the agent's row"
    );
    assert_eq!(
        stored_body(&r, "main"),
        sealed,
        "and left the sealed body and its nonce as they were"
    );
    assert!(saved_agents(&r)[0].body.is_some(), "the body still opens");
}

/// A flush after the recipe ended clears its sealed body, so the prompt leaves the disk with the recipe, whether the
/// running engine ended it, a second instance took the session over with a new record under the same row, or the load
/// ended it.
#[tokio::test]
async fn a_flush_after_the_recipe_ends_clears_its_sealed_body() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert!(stored_body(&r, "main").0.is_some());
    r.state("main", "released").await;
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_body(&r, "main"),
        (None, None, 0),
        "a release ends the recipe and its prompt leaves the registry"
    );

    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert!(stored_body(&r, "main").0.is_some());
    r.event(json!({
        "event": "session_start",
        "instance_id": "second",
        "previous_instance_id": "instance"
    }))
    .await
    .unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_body(&r, "main"),
        (None, None, 0),
        "the replaced record's prompt leaves the registry with the new record's first save"
    );

    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert!(stored_body(&r, "main").0.is_some());
    // The router is down past the entry's expiry, so the load ends the recipe it restores.
    r.advance(400_000);
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        view_of(&second, "session", "main").map(|main| main.cause),
        Some(Reason::ExpiredAtRestart)
    );
    assert_eq!(
        stored_body(&r, "main"),
        (None, None, 0),
        "the recipe the load ended leaves the registry with the load's save"
    );
}

#[tokio::test]
async fn the_shutdown_quiesces_drains_saves_and_then_clears() {
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("sub").await;
    r.state("main", "idle").await;
    r.engine.shutdown().await;

    assert_eq!(
        (
            r.engine.stats().sessions.entries,
            r.engine.stats().warming.retained_bytes
        ),
        (0, 0),
        "the clear came after the save"
    );
    assert_eq!(
        saved_sessions(&r)
            .iter()
            .map(|s| s.session.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["session"]
    );
    assert_eq!(
        saved_agents(&r)
            .iter()
            .map(|a| (a.agent_id.as_str(), a.body.is_some()))
            .collect::<Vec<_>>(),
        vec![("main", true), ("sub", true)],
        "each agent's row and its recipe were saved"
    );
    assert_eq!(
        (
            saved_field(&r, "session", "main", "state"),
            saved_field(&r, "session", "sub", "state")
        ),
        (serde_json::json!("idle"), serde_json::json!("busy"))
    );
}

#[tokio::test]
async fn a_request_that_completes_during_shutdown_is_refused_and_the_save_holds_the_quiesced_state()
{
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.observe(r.observed("late", "main", BODY));
    r.engine.observe(r.selected("late", "a"));
    r.engine.flush_persisted().await;
    let agents = saved_agents(&r);
    r.engine.quiesce();
    // A failover onto the other account, which the quiesced state never saw.
    let BusEvent::AccountSelected(mut failover) = r.selected("late", "b") else {
        unreachable!("the rig builds a selection")
    };
    failover.attempt = 2;
    r.bus.publish(BusEvent::AccountSelected(failover));
    r.bus.publish(r.complete(
        "late",
        Outcome::Succeeded,
        Some(Usage {
            cache_read_tokens: Some(2_000),
            ..Default::default()
        }),
    ));
    r.pump(None).await;
    r.engine.flush_persisted().await;
    r.engine.close();

    assert_eq!(
        saved_agents(&r),
        agents,
        "the saved agent is the quiesced one: the selection moved no account, and the completion armed nothing and \
         credited nothing"
    );
    assert_eq!(
        saved_field(&r, "session", "main", "reason"),
        "awaiting_cache_evidence"
    );
    assert_eq!(r.event(heartbeat()).await.unwrap_err().code, "quiesced");
}

#[tokio::test]
async fn a_head_and_a_chunk_that_land_during_shutdown_are_refused_and_the_save_holds_the_quiesced_state(
) {
    let r = rig(RigSpec::default()).await;
    r.engine.observe(r.observed("late", "main", BODY));
    r.engine.observe(r.selected("late", "a"));
    r.engine.quiesce();
    // Each would write the saved agent if it landed: the head moves the attempt into overage, and the stream's first
    // event arms the schedule.
    r.engine
        .observe(BusEvent::ResponseHead(phoebis_bus::ResponseHead {
            request_id: "late".into(),
            attempt: 1,
            status: 200,
            headers: vec![(
                "anthropic-ratelimit-unified-overage-in-use".into(),
                "true".into(),
            )],
            first_event: None,
            outcome: phoebis_bus::AttemptOutcome::Succeeded,
            cooldown: None,
            written_at: r.now(),
            observed_at: r.now(),
        }));
    r.engine
        .observe(BusEvent::ResponseChunk(phoebis_bus::ResponseChunk {
            request_id: "late".into(),
            attempt: 1,
            index: 0,
            body: Default::default(),
            phase: Some(phoebis_bus::Phase::MessageStart {
                usage: Usage {
                    cache_read_tokens: Some(2_000),
                    ..Default::default()
                },
            }),
        }));
    r.engine.flush_persisted().await;
    r.engine.close();

    let current = saved_field(&r, "session", "main", "current");
    assert_eq!(
        (
            current["in_overage"].clone(),
            current["expected"].clone(),
            saved_field(&r, "session", "main", "expires"),
            saved_field(&r, "session", "main", "reason")
        ),
        (
            json!(false),
            json!(0),
            Value::Null,
            json!("awaiting_cache_evidence")
        ),
        "the saved agent is the quiesced one: the head moved no funding, and the chunk armed nothing"
    );
}

#[tokio::test]
async fn a_compaction_that_completes_during_shutdown_is_refused_and_the_save_holds_the_armed_recipe(
) {
    let mut r = rig(RigSpec::default()).await;
    let turn = r.observe("main").await;
    r.engine.observe(r.observed_with(
        "compaction",
        "main",
        Some("compaction"),
        None,
        &[],
        BODY.as_bytes(),
        "claude-sonnet-4-5",
    ));
    r.engine.quiesce();
    // A succeeded compaction that landed would end the recipe under `compacted`.
    r.engine
        .observe(r.complete("compaction", Outcome::Succeeded, None));
    r.engine.flush_persisted().await;
    r.engine.close();

    assert_eq!(
        (
            saved_field(&r, "session", "main", "current")["id"].clone(),
            saved_field(&r, "session", "main", "expires"),
            saved_field(&r, "session", "main", "reason")
        ),
        (json!(turn), json!(1_300_000), json!("scheduled")),
        "the saved recipe is the turn's, armed until its five-minute entry ends"
    );
}

#[tokio::test]
async fn a_probe_result_that_lands_during_shutdown_leaves_the_save_as_the_quiesce_left_it() {
    let mut r = rig(RigSpec::default()).await;
    r.observe("main").await;
    // The upstream holds the probe, so the shutdown's cancel ends its exchange and the result lands behind the quiesce.
    r.up.push_credential_rule(
        A,
        "/v1/messages",
        Respond::Gated(Box::new(probe_answer(2_000, 0))),
    );
    r.advance(270_000);
    r.engine.step().await;
    wait_for(Duration::from_secs(5), || {
        (r.up.requests().len() == 2).then_some(())
    })
    .await;
    r.engine.shutdown().await;

    assert_eq!(
        (
            saved_field(&r, "session", "main", "reason"),
            saved_field(&r, "session", "main", "failures"),
            saved_field(&r, "session", "main", "paused"),
            saved_field(&r, "session", "main", "retry_at")
        ),
        (json!("probing"), json!(0), json!(false), Value::Null),
        "the canceled probe's result put no retry and no cause into the last save"
    );
    r.up.release();
}

// The test's body runs on a thread apart from the workers, which a held save can leave blocked behind the store's
// connection (see `on_own_thread`), and it waits on the engine's flush counts, which need no timer the workers drive.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_while_an_earlier_save_is_held_lands_both_saves_in_order() {
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.engine.flush_persisted().await;
    r.state("main", "idle").await;
    r.state("sub", "idle").await;
    let held_at = r.now();
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let first = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(4, 4).await;
    // After the held save read its batch: only a later save carries this.
    r.advance(MINUTE);
    let parked = state_of(&r, "main", "parked");
    report(&mut r, parked).await.unwrap();
    let engine = r.engine.clone();
    let shutdown = on_own_thread(async move { engine.shutdown().await });
    // The shutdown's flush has entered and waits on the flush lock the held save holds.
    r.engine.persist_reached(5, 4).await;
    // Released well inside the store's own busy wait, which the case never waits out.
    held.execute_batch("COMMIT").unwrap();
    first.join().unwrap();
    shutdown.join().unwrap();

    let saved = |agent: &str| {
        saved_agents(&r)
            .into_iter()
            .find(|row| row.agent_id == agent)
            .map(|row| row.updated_at)
    };
    assert_eq!(
        (
            saved_field(&r, "session", "main", "state"),
            saved("main")
        ),
        (serde_json::json!("parked"), Some(held_at + MINUTE)),
        "the shutdown's save carried the change the held save missed, so it was still dirty after the held save's \
         acknowledgment"
    );
    assert_eq!(
        (saved_field(&r, "session", "sub", "state"), saved("sub")),
        (serde_json::json!("idle"), Some(held_at)),
        "the held save landed first and retired what it carried, which the shutdown's save left as it found it"
    );
}

// Apart from the workers, and waiting on the flush counts, as the case above explains. The held save writes the rows of
// the second session and of the subagent, so only a removal that its acknowledgment left marked takes them out again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_save_behind_a_held_one_writes_the_removals_and_the_counters_marked_while_it_ran() {
    // Keepalive off, so no recipe is retained and no probe holds a record past its leave.
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy::default(),
        session_expiry: Duration::from_secs(3_600),
        ..on_disk()
    })
    .await;
    let session = rig_session(&r);
    r.observe("main").await;
    r.event(json!({"event": "session_facts", "title": "Survey the breakwater"}))
        .await
        .unwrap();
    r.engine.persist_reached(3, 3).await;
    r.event(session_start("second")).await.unwrap();
    r.engine.persist_reached(4, 4).await;
    r.engine.flush_persisted().await;
    agent_start(&mut r, "sub").await.unwrap();
    r.state("sub", "released").await;
    r.state("main", "idle").await;
    // One millisecond short of the subagent's leave and of the second session's expiry.
    r.advance_attended(3_599_999).await;
    // Built ahead of the hold, since it reads the key's generation from the store.
    let next_request = r.observed("back", "main", &next_turn());
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let first = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(6, 6).await;
    r.advance(1);
    // The second session and the subagent leave the map.
    r.engine.expire();
    // Main's request ends the idle window that opened an hour ago, which counts the pool's buckets.
    r.engine.observe(next_request);
    // The registration leaves the title's kind out, so the stored title leaves.
    r.event(json!({"event": "session_start", "reported_facts": ["agents", "project"]}))
        .await
        .unwrap();
    held.execute_batch("COMMIT").unwrap();
    first.join().unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_sessions(&r)
            .into_iter()
            .map(|row| row.session.session_id)
            .collect::<Vec<_>>(),
        ["session"],
        "the second session's removal"
    );
    assert_eq!(
        saved_agents(&r)
            .into_iter()
            .map(|row| row.agent_id)
            .collect::<Vec<_>>(),
        ["main"],
        "the subagent's removal"
    );
    assert_eq!(
        saved_days(&r),
        BTreeSet::from([r.now() / DAY]),
        "the pool's counters"
    );
    assert_eq!(stored_title(&r, &session), None, "the title's leave");
}

// Apart from the workers, and waiting on the flush counts, as the case above explains.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_failure_keeps_the_rows_dirty_with_their_revisions_and_the_next_flush_writes_them()
{
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_field(&r, "session", "main", "state"), "busy");

    // A save that fails: a trigger in the registry file refuses every session row, which the store's own connection
    // meets on its next write whatever the file's journal mode. The subagent's change is carried by that save and
    // touched by nothing after it.
    r.state("main", "idle").await;
    r.state("sub", "idle").await;
    let conn = registry(&r);
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let failed = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(4, 4).await;
    // Between the failed save's snapshot and its outcome.
    let parked = state_of(&r, "main", "parked");
    report(&mut r, parked).await.unwrap();
    conn.execute_batch(
        "CREATE TRIGGER refuse_insert BEFORE INSERT ON companion_sessions BEGIN SELECT RAISE(ABORT, 'refused'); END; \
         CREATE TRIGGER refuse_update BEFORE UPDATE ON companion_sessions BEGIN SELECT RAISE(ABORT, 'refused'); END; \
         COMMIT;",
    )
    .unwrap();
    failed.join().unwrap();
    assert_eq!(
        (
            saved_field(&r, "session", "main", "state"),
            saved_field(&r, "session", "sub", "state")
        ),
        (serde_json::json!("busy"), serde_json::json!("busy")),
        "the failed save wrote nothing"
    );
    conn.execute_batch("DROP TRIGGER refuse_insert; DROP TRIGGER refuse_update;")
        .unwrap();

    // The next save carries the rows, at the revision the change since left them.
    let last_activity = saved_field(&r, "session", "main", "last_activity");
    conn.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let next = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(5, 5).await;
    r.advance(MINUTE);
    // Between this save's snapshot and its acknowledgment: a presence report moves the idle clock alone.
    let presence = json!({
        "event": "activity",
        "agent_id": "main",
        "kind": "presence",
        "request_generation": r.request_generation("main")
    });
    report(&mut r, presence).await.unwrap();
    conn.execute_batch("COMMIT").unwrap();
    next.join().unwrap();
    assert_eq!(
        (
            saved_field(&r, "session", "main", "state"),
            saved_field(&r, "session", "main", "last_activity"),
            saved_field(&r, "session", "sub", "state")
        ),
        (serde_json::json!("parked"), last_activity, serde_json::json!("idle")),
        "the rows the failure kept dirty landed, the subagent's at the revision the failed save carried, and main's \
         from the snapshot this save read"
    );

    r.engine.flush_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "main", "last_activity"),
        serde_json::json!(r.now()),
        "the change the acknowledgment found newer than its revision stayed dirty and lands now"
    );
}

/// The rig's session as the registry keys its stored sets, read off its saved row.
fn rig_session(r: &Rig) -> SessionRowKey {
    saved_sessions(r)
        .into_iter()
        .find(|row| row.session.session_id == "session")
        .expect("the rig's registration is saved")
        .session
}

/// One stored set of `session`, read through the store and parsed as JSON, `None` where the registry holds no row of
/// that kind and agent.
fn stored_set(r: &Rig, session: &SessionRowKey, kind: FactsKind, agent_id: &str) -> Option<Value> {
    r.h.store
        .load_companion_facts(std::slice::from_ref(session))
        .unwrap()
        .into_iter()
        .find(|set| set.key.kind == kind && set.key.agent_id == agent_id)
        .map(|set| serde_json::from_slice(&set.value.expect("the set opens")).unwrap())
}

fn stored_title(r: &Rig, session: &SessionRowKey) -> Option<Value> {
    stored_set(r, session, FactsKind::Title, "").map(|set| set["title"].clone())
}

// Apart from the workers, and waiting on the flush counts, as the held-save cases above explain. The held save keeps
// any save from reading its batch between the two reports, so the save that carries the set runs behind the
// registration that took the agent's record out of the map.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_reported_ahead_of_a_registration_by_another_instance_reaches_its_row() {
    let mut r = rig(on_disk()).await;
    let session = rig_session(&r);
    let generation = r
        .event(json!({"event": "agent_start", "agent_id": "a1"}))
        .await
        .unwrap()
        .request_generation;
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let first = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(3, 3).await;
    r.event(json!({
        "event": "agent_facts",
        "agent_id": "a1",
        "name": "reviewer",
        "request_generation": generation
    }))
    .await
    .unwrap();
    r.event(json!({
        "event": "session_start",
        "instance_id": "second",
        "previous_instance_id": "instance"
    }))
    .await
    .unwrap();
    held.execute_batch("COMMIT").unwrap();
    first.join().unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_set(&r, &session, FactsKind::Agents, "a1").map(|set| set["name"].clone()),
        Some(json!("reviewer")),
        "the save wrote the set as the report filed it, though the registration replaced the agent's record"
    );
}

// Apart from the workers, and waiting on the flush counts, as the held-save cases above explain. The case starts no
// save of its own until the worker's second one has read its batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_filed_behind_the_snapshot_of_a_held_save_reaches_its_row_with_no_further_report() {
    let mut r = rig(on_disk()).await;
    let session = rig_session(&r);
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    r.event(json!({"event": "session_facts", "title": "Chart the estuary"}))
        .await
        .unwrap();
    // The worker's save for the first title has read its batch and waits in the store.
    r.engine.persist_reached(3, 3).await;
    r.event(json!({"event": "session_facts", "title": "Sound the channel"}))
        .await
        .unwrap();
    held.execute_batch("COMMIT").unwrap();
    // The bound is the failure path alone: a passing run meets the worker's second save at once.
    tokio::time::timeout(Duration::from_secs(10), r.engine.persist_reached(4, 4))
        .await
        .expect("the worker saves once more for the set filed while its save ran");
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_title(&r, &session),
        Some(json!("Sound the channel")),
        "the second set, filed under the first one's key while its save ran, reached the row"
    );
}

#[tokio::test]
async fn a_set_whose_save_failed_reaches_its_row_with_the_next_save() {
    let mut r = rig(on_disk()).await;
    let session = rig_session(&r);
    let conn = registry(&r);
    conn.execute_batch(
        "CREATE TRIGGER refuse_facts BEFORE INSERT ON companion_facts \
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    r.event(json!({"event": "session_facts", "title": "Mark the shoal"}))
        .await
        .unwrap();
    // The worker's save, then one behind it, both under the trigger.
    r.engine.persist_reached(3, 3).await;
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_title(&r, &session),
        None,
        "the failed saves wrote no row"
    );
    conn.execute_batch("DROP TRIGGER refuse_facts;").unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_title(&r, &session),
        Some(json!("Mark the shoal")),
        "the set the failed saves carried stayed filed for the save that lands"
    );
}

// Apart from the workers, and waiting on the flush counts, as the held-save cases above explain. The held save keeps
// any save from reading its batch between the facts report and the registration, so the next save reads both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_filed_ahead_of_a_registration_that_leaves_its_kind_out_reaches_no_row() {
    let mut r = rig(on_disk()).await;
    let session = rig_session(&r);
    let generation = r
        .event(json!({"event": "agent_start", "agent_id": "a1"}))
        .await
        .unwrap()
        .request_generation;
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let first = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(3, 3).await;
    r.event(json!({
        "event": "agent_facts",
        "agent_id": "a1",
        "name": "tide-gauge-reader",
        "request_generation": generation
    }))
    .await
    .unwrap();
    r.event(json!({"event": "session_start", "reported_facts": []}))
        .await
        .unwrap();
    held.execute_batch("COMMIT").unwrap();
    first.join().unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_set(&r, &session, FactsKind::Agents, "a1"),
        None,
        "the set filed ahead of the registration that left its kind out reached no row"
    );
}

// Apart from the workers, and waiting on the flush counts, as the held-save cases above explain. The held save keeps
// any save from reading its batch between the registration and the facts report, so the next save carries the kind's
// leave and the set of that kind in one batch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_filed_behind_a_registration_that_leaves_its_kind_out_reaches_its_row() {
    let mut r = rig(on_disk()).await;
    let session = rig_session(&r);
    r.event(json!({"event": "agent_start", "agent_id": "a1"}))
        .await
        .unwrap();
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = r.engine.clone();
    let first = on_own_thread(async move { engine.flush_persisted().await });
    r.engine.persist_reached(3, 3).await;
    r.event(json!({"event": "session_start", "reported_facts": ["agents", "project"]}))
        .await
        .unwrap();
    r.event(json!({"event": "session_facts", "title": "Rig the storm shutters"}))
        .await
        .unwrap();
    held.execute_batch("COMMIT").unwrap();
    first.join().unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_title(&r, &session),
        Some(json!("Rig the storm shutters")),
        "the title reported behind the registration that left its kind out reached its row"
    );
}

#[tokio::test]
async fn a_refused_registration_of_another_instance_drops_no_stored_kind() {
    let mut r = rig(RigSpec::default()).await;
    let session = rig_session(&r);
    r.event(json!({"event": "session_facts", "title": "Lash the deck cargo"}))
        .await
        .unwrap();
    r.engine.flush_persisted().await;
    let refused = r
        .event(json!({
            "event": "session_start",
            "instance_id": "second",
            "reported_facts": []
        }))
        .await
        .expect_err("a second instance that names none it replaces is refused");
    assert_eq!(
        (refused.status, refused.code.as_str()),
        (409, "instance_conflict")
    );
    r.engine.flush_persisted().await;
    assert_eq!(
        stored_title(&r, &session),
        Some(json!("Lash the deck cargo")),
        "the refused registration that named no kind left the stored title in place"
    );
}

#[tokio::test]
async fn a_sessions_title_and_its_project_set_rest_in_two_rows_each_with_its_own_members() {
    let mut r = rig(on_disk()).await;
    let session = rig_session(&r);
    r.event(json!({
        "event": "session_facts",
        "title": "Trim the mainsail",
        "branch": "harbor-survey"
    }))
    .await
    .unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        (
            stored_set(&r, &session, FactsKind::Title, ""),
            stored_set(&r, &session, FactsKind::Project, "")
        ),
        (
            Some(json!({"title": "Trim the mainsail"})),
            Some(json!({
                "branch": "harbor-survey",
                "cwd": null,
                "project": null,
                "repository": null,
                "repository_root": null
            }))
        ),
        "each row holds the members of its own kind and no other"
    );
}

#[tokio::test]
async fn a_title_reported_once_stays_while_its_session_reports_past_the_cutoff() {
    let mut r = rig(RigSpec::default()).await;
    let session = rig_session(&r);
    let reported_at = r.now();
    r.event(json!({"event": "session_facts", "title": "Survey the breakwater"}))
        .await
        .unwrap();
    // The title lands in a save of its own ahead of the heartbeat, so only a later save's stamp moves its instant.
    r.engine.persist_reached(3, 3).await;
    r.engine.flush_persisted().await;
    r.advance(MINUTE);
    r.event(heartbeat()).await.unwrap();
    let heartbeat_at = r.now();
    r.advance(20_000);
    r.engine.flush_persisted().await;
    let title = || async {
        r.engine
            .stored_facts(vec![session.clone()])
            .await
            .remove(&session)
            .and_then(|stored| stored.session.title().map(str::to_string))
    };
    r.h.store
        .purge_companion_facts(None, reported_at + 30_000)
        .unwrap();
    assert_eq!(
        title().await.as_deref(),
        Some("Survey the breakwater"),
        "the title ages from its session's last report and not from its own"
    );
    r.h.store
        .purge_companion_facts(None, heartbeat_at + 1)
        .unwrap();
    assert_eq!(
        title().await,
        None,
        "the title leaves once the cutoff passes its session's last report"
    );
}

/// The wasted probes the ledger has settled, by reason, once `probes` of them have landed.
async fn wasted(r: &Rig, probes: u64) -> BTreeMap<String, u64> {
    wait_for(Duration::from_secs(30), || {
        let rows =
            r.db.read_blocking(|c| {
                read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
        for row in rows.iter().filter(|row| row.kind == "probe") {
            for (reason, count) in &row.wasted_probe_reasons {
                *reasons.entry(reason.clone()).or_default() += count;
            }
        }
        (reasons.values().sum::<u64>() == probes).then_some(reasons)
    })
    .await
}

/// Two sessions under the default limits: `session` with its main agent and a recipe probed once, saved first, and
/// `newer`, saved a minute later, with its main agent's recipe and a subagent that retains nothing. Answers the two
/// recipes' sizes, the older first.
async fn two_sessions() -> (Rig, usize, usize) {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    // One probe the next request has not answered yet, which a disposal settles as wasted.
    r.advance_attended(270_000).await;
    r.step().await;
    let older = r.engine.stats().warming.retained_bytes;
    r.engine.flush_persisted().await;
    r.advance(MINUTE);
    r.event(session_start("newer")).await.unwrap();
    r.event(json!({"event": "agent_start", "session_id": "newer", "agent_id": "sub"}))
        .await
        .unwrap();
    observe_on(&mut r, "newer", "main").await;
    let newer = r.engine.stats().warming.retained_bytes - older;
    r.engine.flush_persisted().await;
    assert_eq!((saved_sessions(&r).len(), saved_agents(&r).len()), (2, 3));
    (r, older, newer)
}

#[tokio::test]
async fn a_restart_under_smaller_limits_restores_the_newest_rows_and_disposes_the_rest() {
    let rows = |r: &Rig| {
        saved_agents(r)
            .iter()
            .map(|a| {
                (
                    a.session.session_id.clone(),
                    a.agent_id.clone(),
                    a.body.is_some(),
                )
            })
            .collect::<Vec<_>>()
    };
    let row =
        |session: &str, agent: &str, recipe: bool| (session.to_string(), agent.to_string(), recipe);

    for limits in [
        SessionCaps {
            max_sessions: 1,
            ..SessionCaps::default()
        },
        SessionCaps {
            max_agents: 2,
            ..SessionCaps::default()
        },
    ] {
        let (r, _, newer) = two_sessions().await;
        let second = r
            .restart_with_limits(limits.clone(), KeepaliveLimits::default())
            .await;
        second.load_persisted().await;
        let stats = second.stats();
        assert_eq!(
            (
                stats.sessions.entries,
                stats.sessions.agents,
                stats.warming.retained_bytes
            ),
            (1, 2, newer),
            "{limits:?}"
        );
        assert_eq!(
            wasted(&r, 1).await,
            BTreeMap::from([("evicted".to_string(), 1)]),
            "the disposed recipe's probe is wasted under the eviction: {limits:?}"
        );
        assert_eq!(
            rows(&r),
            vec![row("newer", "main", true), row("newer", "sub", false)],
            "{limits:?}"
        );
        assert_eq!(
            saved_sessions(&r)
                .iter()
                .map(|s| s.session.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["newer"],
            "{limits:?}"
        );
    }

    let (r, older, newer) = two_sessions().await;
    let limits = KeepaliveLimits {
        max_retained_bytes: older + newer - 1,
    };
    let second = r.restart_with_limits(SessionCaps::default(), limits).await;
    second.load_persisted().await;
    let stats = second.stats();
    assert_eq!(
        (
            stats.sessions.entries,
            stats.sessions.agents,
            stats.warming.retained_bytes
        ),
        (2, 3, newer)
    );
    assert_eq!(
        view_of(&second, "session", "main").map(|main| main.cause),
        Some(Reason::Evicted)
    );
    assert_eq!(
        wasted(&r, 1).await,
        BTreeMap::from([("evicted".to_string(), 1)])
    );
    assert_eq!(
        recipe_agents(&second, "desktop", "newer"),
        vec!["main".to_string()]
    );
    assert!(recipe_agents(&second, "desktop", "session").is_empty());
    assert_eq!(
        rows(&r),
        vec![
            row("newer", "main", true),
            row("newer", "sub", false),
            row("session", "main", false)
        ],
        "the older recipe's prompt left the registry with it"
    );
}

/// A session holds a slot from its first real request, so a restart under a session cap of one restores the session
/// that sent one with its recipe, though the load reaches the newer session that registered and sent nothing first,
/// and the newer one keeps its entry.
#[tokio::test]
async fn a_restart_under_the_session_cap_restores_the_session_that_sent_a_request_beside_a_newer_one_that_sent_none(
) {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    r.advance(MINUTE);
    r.event(session_start("newer")).await.unwrap();
    r.engine.flush_persisted().await;
    let second = r
        .restart_with_limits(
            SessionCaps {
                max_sessions: 1,
                ..SessionCaps::default()
            },
            KeepaliveLimits::default(),
        )
        .await;
    second.load_persisted().await;
    assert_eq!(
        (
            recipe_agents(&second, "desktop", "session"),
            second.stats().sessions.entries
        ),
        (vec!["main".to_string()], 2)
    );
}

/// A session row an earlier build saved carries no `slotted`, and that build wrote the request time only at a request
/// that took the slots, so a session that sent a request before the upgrade loads holding its slot: under a session cap
/// of one, a second session's first request is refused.
#[tokio::test]
async fn a_saved_session_without_its_slot_member_holds_its_slot_where_it_carries_a_request_time() {
    let mut r = rig(on_disk()).await;
    r.event(session_start("second"))
        .await
        .expect("the default caps leave room for a second session");
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let mut row = saved_sessions(&r)
        .into_iter()
        .find(|row| row.session.session_id == "session")
        .expect("the rig's session row");
    let mut payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
    payload
        .as_object_mut()
        .expect("the payload is an object")
        .remove("slotted")
        .expect("this build saves the member");
    row.payload = payload.to_string();
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions: vec![row],
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r
        .restart_with_limits(
            SessionCaps {
                max_sessions: 1,
                ..SessionCaps::default()
            },
            KeepaliveLimits::default(),
        )
        .await;
    second.load_persisted().await;
    let BusEvent::RequestObserved(mut observed) = r.observed("first", "main", BODY) else {
        unreachable!("observed builds an observation")
    };
    observed.session_id = Some("second".into());
    second.observe(BusEvent::RequestObserved(observed));
    let cause = second
        .recipes()
        .into_iter()
        .find(|line| line.session_id == "second" && line.agent_id == "main")
        .map(|line| line.cause);
    assert_eq!(
        cause,
        Some(Reason::SessionLimit),
        "the restored session holds the one slot"
    );
}

/// A request refused the slot saves the session's request time, so a refused session that comes back from a restart is
/// held until one expiry after its newest refused request, as the engine that refused it holds it, and leaves then.
#[tokio::test]
async fn a_refused_session_restored_by_a_restart_leaves_one_expiry_after_its_newest_refused_request(
) {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 1,
            ..SessionCaps::default()
        },
        ..on_disk()
    })
    .await;
    // Under a second key, since the rig's session fills its own key's bound of one session with no slot, and once it
    // takes the router's one slot no session registers.
    let laptop = r.add_key("laptop").await;
    r.event_as(&laptop, session_start("other"))
        .await
        .expect("the rig's session has sent nothing, so it holds no slot");
    r.observe("main").await;
    r.engine.flush_persisted().await;
    // Off the bus, since the relay would take the request under the second key's secret, and a refused arrival keeps
    // nothing that its completion reads.
    let refused = |id: &str| {
        let BusEvent::RequestObserved(mut observed) = r.observed_under("laptop", id, "main", BODY)
        else {
            unreachable!("observed builds an observation")
        };
        observed.session_id = Some("other".into());
        r.engine.observe(BusEvent::RequestObserved(observed));
    };
    // Inside the lease, so no lapse saves the session's row beside the refused requests.
    r.advance(30_000);
    refused("first");
    r.advance(30_000);
    refused("second");
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    let cause = || {
        second
            .recipes()
            .into_iter()
            .find(|line| {
                line.key_id == "laptop" && line.session_id == "other" && line.agent_id == "main"
            })
            .map(|line| line.cause)
    };
    r.advance(DAY - 1);
    assert_eq!(
        cause(),
        Some(Reason::SessionLimit),
        "one millisecond short of one expiry after the newest refused request"
    );
    r.advance(1);
    assert_eq!(cause(), None, "one expiry after the newest refused request");
}

/// The three sessions have sent nothing, and the rig's session and `a` report after `b`, so `b` holds the oldest last
/// report though it registered last.
#[tokio::test]
async fn a_restart_under_a_lower_session_bound_keeps_the_keys_sessions_with_no_slot_whose_last_reports_are_newest(
) {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_sessions: 3,
            ..SessionCaps::default()
        },
        ..on_disk()
    })
    .await;
    r.advance(1_000);
    r.event(session_start("a")).await.unwrap();
    r.advance(1_000);
    r.event(session_start("b")).await.unwrap();
    r.advance(1_000);
    r.event(heartbeat()).await.unwrap();
    r.advance(1_000);
    r.event(json!({"event": "heartbeat", "session_id": "a"}))
        .await
        .unwrap();
    r.engine.flush_persisted().await;
    let second = r
        .restart_with_limits(
            SessionCaps {
                max_sessions: 2,
                ..SessionCaps::default()
            },
            KeepaliveLimits::default(),
        )
        .await;
    second.load_persisted().await;
    let sessions = second.sessions();
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "session"]
    );
}

/// Each of the two sessions holds main and one agent and has sent nothing, and `newer` registers a second after the
/// rig's session reported last.
#[tokio::test]
async fn a_restart_under_a_lower_agent_bound_keeps_the_keys_session_with_no_slot_whose_last_report_is_newer(
) {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_agents: 4,
            ..SessionCaps::default()
        },
        ..on_disk()
    })
    .await;
    r.event(json!({"event": "agent_start", "agent_id": "w1"}))
        .await
        .unwrap();
    r.advance(1_000);
    r.event(session_start("newer")).await.unwrap();
    r.event(json!({"event": "agent_start", "session_id": "newer", "agent_id": "w1"}))
        .await
        .unwrap();
    r.engine.flush_persisted().await;
    let second = r
        .restart_with_limits(
            SessionCaps {
                max_agents: 2,
                ..SessionCaps::default()
            },
            KeepaliveLimits::default(),
        )
        .await;
    second.load_persisted().await;
    let sessions = second.sessions();
    assert_eq!(
        sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect::<Vec<_>>(),
        vec!["newer"]
    );
}

/// A session the load admits can still carry more agents than the limit leaves room for: the subagent past it is
/// disposed on its own, and the probe it paid for and nobody answered settles under the eviction.
#[tokio::test]
async fn a_subagent_past_the_agent_limit_is_disposed_alone_and_its_unanswered_probe_settles() {
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("sub").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    let main_bytes = {
        let agents = saved_agents(&r);
        agents
            .iter()
            .find(|a| a.agent_id == "main")
            .map(|a| a.body_size)
            .unwrap()
    };
    assert_eq!(
        (
            saved_unanswered(&r, "session", "main"),
            saved_unanswered(&r, "session", "sub")
        ),
        (1, 1)
    );
    let second = r
        .restart_with_limits(
            SessionCaps {
                max_agents: 1,
                ..SessionCaps::default()
            },
            KeepaliveLimits::default(),
        )
        .await;
    second.load_persisted().await;
    let stats = second.stats();
    assert_eq!(
        (
            stats.sessions.entries,
            stats.sessions.agents,
            stats.warming.retained_bytes
        ),
        (1, 1, main_bytes),
        "the session and its main agent load"
    );
    assert_eq!(
        wasted(&r, 1).await,
        BTreeMap::from([("evicted".to_string(), 1)]),
        "the subagent's probe is wasted under the eviction, and main's stays unanswered"
    );
    second.flush_persisted().await;
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    assert_eq!(
        saved_agents(&r)
            .iter()
            .map(|a| a.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["main"],
        "the disposed subagent's row left the registry"
    );
}

/// An `agent_start` for `agent` on the rig's own session, with the refusal's code and status.
async fn agent_start(r: &mut Rig, agent: &str) -> Result<(), (String, u16)> {
    r.event(json!({"event": "agent_start", "agent_id": agent}))
        .await
        .map(|_| ())
        .map_err(|refused| (refused.code, refused.status))
}

/// A released record holds its slot of the agent cap until it leaves one cache TTL after its release, so a session at
/// the cap admits a new agent once its released records have left.
#[tokio::test]
async fn a_session_at_the_agent_limit_frees_a_slot_when_its_released_record_leaves() {
    let mut r = rig(RigSpec {
        session_caps: SessionCaps {
            max_agents: 2,
            ..SessionCaps::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.observe("main").await;
    agent_start(&mut r, "worker").await.unwrap();
    assert_eq!(
        agent_start(&mut r, "other").await,
        Err(("agent_limit".to_string(), 429)),
        "main and the worker fill the cap"
    );
    r.state("worker", "released").await;
    assert_eq!(
        agent_start(&mut r, "other").await,
        Err(("agent_limit".to_string(), 429)),
        "the released record still holds its slot"
    );
    r.advance_attended(3_599_999).await;
    assert_eq!(
        (
            agent_start(&mut r, "other").await,
            r.engine.stats().sessions.agents
        ),
        (Err(("agent_limit".to_string(), 429)), 2),
        "until one cache TTL has passed since the release"
    );
    r.advance_attended(1).await;
    r.step().await;
    assert_eq!(
        r.engine.stats().sessions.agents,
        1,
        "the leave frees the released record's slot"
    );
    assert_eq!(agent_start(&mut r, "other").await, Ok(()));
    assert_eq!(r.engine.stats().sessions.agents, 2);
}

/// A flush saves the one probe nobody answered with the band and the exchange instant that its settlement reads after a
/// restart. A restarted engine then loads the agent with the view the first engine gives, and right behind the load
/// main still reads busy in its lifecycle, in the busy count and in the summary's state.
#[tokio::test]
async fn a_flush_saves_an_unanswered_probe_with_its_band_and_its_exchange_instant_and_a_restart_loads_it(
) {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_unanswered(&r, "session", "main"),
        1,
        "the saved row holds the one unanswered probe"
    );
    let payload = saved_of(&r.h.store, "session", "main").unwrap();
    let probe = &payload["unanswered"][0];
    assert_eq!(
        (probe["at"].as_i64(), probe["band"].as_str()),
        (Some(NOW + 270_000), Some("standard")),
        "{probe}"
    );
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        serde_json::to_value(view_of(&second, "session", "main").unwrap()).unwrap(),
        serde_json::to_value(r.view("main")).unwrap(),
        "the restarted engine's view of the agent equals the first engine's"
    );
    // The save held the session attended, so for one lease length behind the load busy main keeps its word on the
    // session's row, its place in the busy count and the summary's state, though the load restores it silent.
    assert_eq!(
        (
            lifecycle_of(&second, "session", "main"),
            second.agent_counts().busy,
            serde_json::to_value(second.sessions()[0].keepalive.state).unwrap(),
        ),
        (Some(Lifecycle::Busy), 1, json!("busy")),
        "{:?}",
        second.sessions()
    );
}

/// A released record's leave rides its saved row, so a restart restores the record with it and the first tick past
/// the leave removes the record and its row.
#[tokio::test]
async fn a_restored_released_record_leaves_at_the_first_tick_past_its_saved_leave() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    agent_start(&mut r, "sub").await.unwrap();
    let released_at = r.now();
    r.state("sub", "released").await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_field(&r, "session", "sub", "leaves_at"),
        serde_json::json!(released_at + 3_600_000),
        "the save writes the leave"
    );
    let second = r.restart().await;
    second.load_persisted().await;
    r.advance(3_599_999);
    second.step().await;
    assert_eq!(
        lifecycle_of(&second, "session", "sub"),
        Some(Lifecycle::Released),
        "the restored record is held until its leave"
    );
    r.advance(1);
    second.step().await;
    assert!(
        lifecycle_of(&second, "session", "sub").is_none(),
        "the first tick past the leave removes the record"
    );
    assert_eq!(second.stats().sessions.agents, 1);
    second.flush_persisted().await;
    assert_eq!(
        saved_agents(&r)
            .iter()
            .map(|a| a.agent_id.as_str())
            .collect::<Vec<_>>(),
        vec!["main"],
        "the record's row left the registry with it"
    );
}

/// A saved released record whose leave passed while the router was down is left out at the load, as the first tick's
/// sweep would have removed it, so it takes no slot of the agent cap: with two such records saved beside main and a
/// live agent, the live agent loads under a cap of three, and a new agent registers at once.
#[tokio::test]
async fn a_saved_released_record_whose_leave_passed_while_the_router_was_down_does_not_load() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    agent_start(&mut r, "worker").await.unwrap();
    r.engine.flush_persisted().await;
    // Saved after the worker, so the load reaches the released records before it.
    r.advance_attended(1_000).await;
    for sub in ["sub-a", "sub-b"] {
        agent_start(&mut r, sub).await.unwrap();
        r.state(sub, "released").await;
    }
    r.engine.flush_persisted().await;
    r.advance(3_600_000);
    r.engine = r
        .restart_with_limits(
            SessionCaps {
                max_agents: 3,
                ..SessionCaps::default()
            },
            KeepaliveLimits::default(),
        )
        .await;
    r.engine.load_persisted().await;
    let loaded = |r: &Rig, agent: &str| r.lifecycle(agent).is_some();
    assert_eq!(
        (
            loaded(&r, "sub-a"),
            loaded(&r, "sub-b"),
            loaded(&r, "worker"),
            r.engine.stats().sessions.agents
        ),
        (false, false, true, 2),
        "the released records do not load, and the live worker loads under the cap"
    );
    r.reregister().await;
    assert_eq!(
        agent_start(&mut r, "other").await,
        Ok(()),
        "a new agent registers under the cap at once"
    );
    assert_eq!(r.engine.stats().sessions.agents, 3);
    r.engine.flush_persisted().await;
    let mut saved: Vec<String> = saved_agents(&r)
        .into_iter()
        .map(|agent| agent.agent_id)
        .collect();
    saved.sort();
    assert_eq!(
        saved,
        vec!["main", "other", "worker"],
        "the released records' rows left the registry"
    );
}

/// A saved released record whose payload carries no leave loads with none and stays past the hour a leave would have
/// ended, as serde reads a missing `Option` member.
#[tokio::test]
async fn a_saved_released_record_without_a_leave_loads_with_none_and_stays() {
    let mut r = rig(on_disk()).await;
    agent_start(&mut r, "sub").await.unwrap();
    r.state("sub", "released").await;
    r.engine.flush_persisted().await;
    let (sessions, mut agents) = (
        saved_sessions(&r),
        r.h.store.load_engine_state().unwrap().agents,
    );
    for row in agents.iter_mut().filter(|row| row.agent_id == "sub") {
        let mut payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
        payload
            .as_object_mut()
            .expect("the payload is an object")
            .remove("leaves_at");
        row.payload = payload.to_string();
    }
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            agents,
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    assert!(
        lifecycle_of(&second, "session", "sub").is_some(),
        "the record without a leave loads"
    );
    r.advance(3_600_000);
    second.step().await;
    assert_eq!(
        lifecycle_of(&second, "session", "sub"),
        Some(Lifecycle::Released),
        "a record with no leave stays"
    );
}

/// A flush saves the one probe the idle limit left pending with its pending label, and with what its settlement in
/// overage reads: its band, its exchange instant and no account tier. A restarted engine then loads the agent with the
/// view the first engine gives.
#[tokio::test]
async fn a_flush_saves_a_pending_probe_with_its_label_its_band_its_exchange_instant_and_no_tier_and_a_restart_loads_it(
) {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let mut r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        pool: PoolSpec {
            overage_policy: phoebis_store::OveragePolicy::Allow,
            ..PoolSpec::default()
        },
        tier: Some("default_claude_max_5x"),
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 500,
            ..KeepalivePolicy::default()
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    // The probe reads the prefix back and its answer reports overage in use.
    r.up.push_credential_rule(OAUTH, "/v1/messages", overage_in_use_answer("true"));
    r.advance(270_000);
    r.step().await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::IdleLimit,
        "the idle limit left the probe pending"
    );
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_unanswered(&r, "session", "main"),
        1,
        "the saved row holds the one probe the idle limit left pending"
    );
    let payload = saved_of(&r.h.store, "session", "main").unwrap();
    let kept = &payload["kept"][0];
    assert_eq!(kept["pending"].as_str(), Some("idle_limit"), "{kept}");
    // A probe in overage settles in dollars, so the settlement read no account tier.
    assert_eq!(
        (
            kept["tier"].is_null(),
            kept["at"].as_i64(),
            kept["band"].as_str(),
        ),
        (true, Some(NOW + 270_000), Some("standard")),
        "{kept}"
    );
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        serde_json::to_value(view_of(&second, "session", "main").unwrap()).unwrap(),
        serde_json::to_value(r.view("main")).unwrap(),
        "the restarted engine's view of the agent equals the first engine's"
    );
}

/// A flush saves the class that a usage-based seat's facts carried on its observation, its unanswered probe and the
/// probe the idle limit left pending, which its probes settle under. A restarted engine loads the agent with the view
/// the first engine gives, and it loads a payload written before the class rode the records too.
#[tokio::test]
async fn a_flush_saves_the_class_of_a_seats_records_and_a_payload_from_before_the_class_loads() {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let mut r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        tier: Some("default_claude_zero"),
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 500,
            ..KeepalivePolicy::default()
        },
        ..on_disk()
    })
    .await;
    // The record's kind and class at `pointer` in a saved agent's payload.
    let class_at = |payload: &str, pointer: &str| {
        let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
        let record = payload.pointer(pointer).cloned().unwrap_or_default();
        (
            record["kind"].as_str().map(String::from),
            record["usage_based"].as_bool(),
        )
    };
    // A payload from before the class: the member leaves each record it rides on.
    let from_before = |rows: &[KeepaliveAgentRow], pointers: &[&str]| {
        let mut rows = rows.to_vec();
        let mut payload: serde_json::Value = serde_json::from_str(&rows[0].payload).unwrap();
        for pointer in pointers {
            payload
                .pointer_mut(pointer)
                .and_then(serde_json::Value::as_object_mut)
                .unwrap()
                .remove("usage_based");
        }
        rows[0].payload = payload.to_string();
        rows
    };
    let seat = (Some("oauth".to_string()), Some(true));
    r.observe("main").await;
    r.up.push_credential_rule(OAUTH, "/v1/messages", probe_answer(2_000, 0));
    r.advance(270_000);
    r.step().await;
    r.engine.flush_persisted().await;
    let (open_sessions, open_agents) = (saved_sessions(&r), saved_agents(&r));
    assert_eq!(
        (
            class_at(&open_agents[0].payload, "/current"),
            class_at(&open_agents[0].payload, "/unanswered/0")
        ),
        (seat.clone(), seat.clone()),
        "the save writes the class the selection and the probe's answer carried"
    );
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions: open_sessions,
            warming_agents: from_before(&open_agents, &["/current", "/unanswered/0"]),
            ..EngineBatch::default()
        })
        .unwrap();
    let older = r.restart().await;
    older.load_persisted().await;
    assert_eq!(
        older.stats().warming.retained_bytes,
        r.engine.stats().warming.retained_bytes,
        "an observation from before the class loads"
    );
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::IdleLimit,
        "the idle limit left the probe pending"
    );
    r.engine.flush_persisted().await;
    let (sessions, agents) = (saved_sessions(&r), saved_agents(&r));
    assert_eq!(
        class_at(&agents[0].payload, "/kept/0"),
        seat,
        "the pending probe keeps the class its answer carried"
    );
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        serde_json::to_value(view_of(&second, "session", "main").unwrap()).unwrap(),
        serde_json::to_value(r.view("main")).unwrap(),
        "the restarted engine's view of the agent equals the first engine's"
    );
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            warming_agents: from_before(&agents, &["/kept/0"]),
            ..EngineBatch::default()
        })
        .unwrap();
    let third = r.restart().await;
    third.load_persisted().await;
    assert!(
        view_of(&third, "session", "main").is_some(),
        "a pending probe from before the class loads"
    );
}

/// A probe saved with a null speed, as a payload an earlier build saved holds one whose answer named no speed, comes
/// back from a restart and settles at the standard speed. Main's request asks fast, so the saved row's `fast` beside
/// the null speed reads true, and a restore that took the speed from the recipe would settle the probe fast.
#[tokio::test]
async fn a_saved_probe_whose_speed_reads_null_restores_and_settles_at_standard() {
    let mut r = rig(on_disk()).await;
    r.observe_with("main", &fast_body()).await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    let (sessions, mut agents) = (saved_sessions(&r), saved_agents(&r));
    let mut payload: serde_json::Value = serde_json::from_str(&agents[0].payload).unwrap();
    payload["unanswered"][0]["usage"]["speed"] = serde_json::Value::Null;
    agents[0].payload = payload.to_string();
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            warming_agents: agents,
            ..EngineBatch::default()
        })
        .unwrap();
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    // The companion takes the restored session back and reports main released, which settles the probe as wasted, so
    // the one wasted row below is the probe saved with a null speed coming back.
    r.reregister().await;
    r.state("main", "released").await;
    r.engine.flush_persisted().await;
    let speeds: Vec<String> = wasted_rows(&r)
        .await
        .into_iter()
        .map(|row| row.speed)
        .collect();
    assert_eq!(
        speeds,
        vec!["standard".to_string()],
        "the restored probe settled at the standard speed"
    );
}

/// A prior saved with no end, as an earlier build saved one for an agent with no probe to read, leaves the agent's
/// recipe in place at the load, so a restarted engine gives the view the first engine gives.
#[tokio::test]
async fn a_saved_prior_with_no_end_keeps_its_recipe_at_the_load() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let (sessions, mut agents) = (saved_sessions(&r), saved_agents(&r));
    let mut payload: serde_json::Value = serde_json::from_str(&agents[0].payload).unwrap();
    payload["current"]["prior"] = json!({
        "account": null,
        "covered": false,
        "unit": null,
        "window": "seven_day",
        "model": "claude-sonnet-4-5",
        "fast": false,
        "real_at": NOW,
        "ttl_ms": 300_000,
        "until": null,
    });
    agents[0].payload = payload.to_string();
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            warming_agents: agents,
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        serde_json::to_value(view_of(&second, "session", "main").unwrap()).unwrap(),
        serde_json::to_value(r.view("main")).unwrap(),
        "the restarted engine's view of the agent equals the first engine's"
    );
}

/// A warming row as the release 0.1.0 saved it carries `poisoned` in its observation, `longest_ttl_ms` in its recipe,
/// an `id` and a `window` in an unanswered probe and a `window` in a kept probe, and this build's structs carry none of
/// them. A restarted engine reads past the five and lists the agent's recipe, so an instance upgraded from 0.1.0 keeps
/// its warming rows.
#[tokio::test]
async fn a_warming_row_of_the_released_form_loads_with_its_recipe() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    let (sessions, mut agents) = (saved_sessions(&r), saved_agents(&r));
    let mut payload: Value = serde_json::from_str(&agents[0].payload).unwrap();
    // The flow keeps no probe, so the unanswered one in the kept form gives the row a kept probe to carry its window.
    let mut kept = payload["unanswered"][0].clone();
    let members = kept
        .as_object_mut()
        .expect("the row holds an unanswered probe");
    let expires = members.remove("expires").unwrap();
    members.remove("model");
    members.insert("key_generation".into(), payload["key_generation"].clone());
    members.insert("pool_id".into(), payload["pool_id"].clone());
    members.insert("canonical_model".into(), payload["canonical_model"].clone());
    members.insert("entry_expires".into(), expires);
    members.insert("pending".into(), Value::Null);
    payload["kept"] = json!([kept]);
    payload["current"]["poisoned"] = json!(false);
    payload["current"]["recipe"]["longest_ttl_ms"] = json!(300_000);
    payload["unanswered"][0]["id"] = json!("probe-1");
    payload["unanswered"][0]["window"] = json!("five_hour");
    payload["kept"][0]["window"] = json!("five_hour");
    agents[0].payload = payload.to_string();
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            warming_agents: agents,
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    let first = r.view("main");
    assert_eq!(
        view_of(&second, "session", "main").map(|view| (view.model, view.state)),
        Some((first.model, first.state)),
        "the restarted engine lists the recipe of the row of the released form"
    );
}

/// A probe left unanswered at a save settles as wasted after the load, and a due probe the restored recipe withholds
/// files its skip. Both rows key the client, the user agent, the request class and the effort of the request the recipe
/// came from, so a restarted router files neither the client nor the user agent under the reserved ones, and neither
/// row under no class or no effort.
#[tokio::test]
async fn a_restored_recipes_settlement_and_skip_key_the_client_and_the_user_agent_of_its_request() {
    let mut r = rig(on_disk()).await;
    let BusEvent::RequestObserved(mut observed) = r.observed("first", "main", BODY) else {
        unreachable!("the rig builds an observation")
    };
    observed.client.class = "claude-code/desk".into();
    observed.client.request_class = Some("main".into());
    observed.shape.effort = Some("xhigh".into());
    for (name, value) in &mut observed.headers {
        if name == "user-agent" {
            *value = "claude-cli/2.1.301 (external, desk)".into();
        }
    }
    r.pin("main", "claude-sonnet-4-5", "a").await;
    r.engine.observe(BusEvent::RequestObserved(observed));
    r.engine.observe(r.selected("first", "a"));
    let written = Usage {
        cache_write_5m_tokens: Some(2_000),
        ..Default::default()
    };
    r.engine
        .observe(BusEvent::ResponseChunk(phoebis_bus::ResponseChunk {
            request_id: "first".into(),
            attempt: 1,
            index: 0,
            body: Default::default(),
            phase: Some(phoebis_bus::Phase::MessageStart {
                usage: written.clone(),
            }),
        }));
    r.engine
        .observe(r.complete("first", Outcome::Succeeded, Some(written)));
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_unanswered(&r, "session", "main"),
        1,
        "one probe left unanswered"
    );
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.reregister().await;
    // The events route refuses the key of a disabled pool, so the companion sends no report there: the heartbeats go
    // out ahead of the disable, and the release behind the pool's enable.
    r.advance_attended(270_000).await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = false;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::PoolDisabled,
        "the restored recipe's due probe was withheld"
    );
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = true;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.state("main", "released").await;
    r.engine.flush_persisted().await;
    r.ledger.clone().shutdown().await.unwrap();
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let keys = |held: fn(&phoebis_ledger::RollupRow) -> bool| {
        rows.iter()
            .filter(|row| held(row))
            .map(|row| {
                (
                    row.client.clone(),
                    row.user_agent.clone(),
                    row.request_class.clone(),
                    row.effort.clone(),
                )
            })
            .collect::<Vec<_>>()
    };
    let recipe = [(
        "claude-code/desk".to_string(),
        "claude-cli/2.1.301".to_string(),
        "main".to_string(),
        "xhigh".to_string(),
    )];
    assert_eq!(
        keys(|row| row.wasted_probes > 0),
        recipe,
        "the settlement: {rows:?}"
    );
    assert_eq!(
        keys(|row| row.probes_skipped > 0),
        recipe,
        "the skip: {rows:?}"
    );
}

/// One hold withholds one probe however many ticks it spans. The save keeps the mark that the hold already counted its
/// probe, so the ticks of a restarted router under the same hold file no second skip.
#[tokio::test]
async fn a_hold_that_spans_a_restart_files_one_skip_for_its_one_withheld_probe() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = false;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.advance(10_000);
    r.step().await;
    settle_ledger(&r, &mut 0).await;
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let skipped: u64 = rows
        .iter()
        .filter(|row| row.kind == "probe")
        .map(|row| row.probes_skipped)
        .sum();
    assert_eq!(
        skipped, 1,
        "the probe due at 270 s is the one the disabled pool withheld: {rows:?}"
    );
}

/// A hold's skip waits for the save that carries the hold's mark. An engine that stops ahead of that save sends no
/// skip, and the next engine loads the recipe unmarked and holds it again, so the one withheld probe is filed once.
#[tokio::test]
async fn a_held_probes_skip_that_no_save_followed_is_filed_once_behind_the_load_and_the_next_hold()
{
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    r.advance_attended(270_000).await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = false;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.advance(10_000);
    r.step().await;
    r.engine.flush_persisted().await;
    settle_ledger(&r, &mut 0).await;
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let skipped: u64 = rows
        .iter()
        .filter(|row| row.kind == "probe")
        .map(|row| row.probes_skipped)
        .sum();
    assert_eq!(
        skipped, 1,
        "the probe due at 270 s is the one the disabled pool withheld: {rows:?}"
    );
}

/// A skip that waits for a save keeps the instant of its hold, so a save that lands in the next hour files it in the
/// hour in which the gate withheld the probe. Main's request at 3,319 s comes due at 3,589 s, and the pool holds it at
/// 3,599 s, the first hour's last second and inside the request's entry, which ends at 3,619 s.
#[tokio::test]
async fn a_skip_held_before_an_hours_end_and_saved_after_it_files_in_the_hour_of_its_hold() {
    let mut r = rig(on_disk()).await;
    r.advance_attended(3_319_000 - r.now()).await;
    r.observe("main").await;
    r.advance_attended(280_000).await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = false;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    r.advance(2_000);
    r.engine.flush_persisted().await;
    settle_ledger(&r, &mut 0).await;
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let skips: Vec<(i64, u64)> = rows
        .iter()
        .filter(|row| row.kind == "probe" && row.probes_skipped > 0)
        .map(|row| (row.hour, row.probes_skipped))
        .collect();
    assert_eq!(
        skips,
        vec![(0, 1)],
        "the hold at 3,599 s falls in the hour that starts at 0, and the save at 3,601 s in the next one: {rows:?}"
    );
}

/// The rig's body on Claude Opus 5.5 asked fast, a model the upstream serves fast.
fn fast_body() -> String {
    BODY.replace("claude-sonnet-4-5", "claude-opus-5-5")
        .replacen('{', r#"{"speed":"fast","#, 1)
}

/// An answer reading the 2,000-token prefix back, served fast.
fn fast_read_back() -> Respond {
    Respond::Json {
        status: 200,
        headers: vec![],
        body: br#"{"id":"msg_p","type":"message","content":[],"usage":{"input_tokens":0,"cache_read_input_tokens":2000,"cache_creation_input_tokens":0,"output_tokens":0,"speed":"fast"}}"#.to_vec(),
    }
}

/// The funding and the speed of each skip row that main's restored recipe files: main's request on `body` through
/// `secret`, answered by `answer`, a save and a restart, then the pool disabled across the probe due at 270 s and a
/// save behind the hold.
async fn restored_skip_rows(
    mut r: Rig,
    secret: &str,
    body: &str,
    answer: Respond,
) -> Vec<(String, String)> {
    r.up.push_credential_rule(secret, "/v1/messages", answer);
    r.observe_with("main", body).await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = false;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    r.engine.flush_persisted().await;
    settle_ledger(&r, &mut 0).await;
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    rows.into_iter()
        .filter(|row| row.kind == "probe" && row.probes_skipped > 0)
        .map(|row| (row.funding, row.speed))
        .collect()
}

/// A restored recipe's skip files under the kind of the account its request ran on and the speed its body asked, so a
/// fast recipe on an API key files `billed` and `fast` after a restart.
#[tokio::test]
async fn a_skip_after_a_restart_files_under_the_funding_and_the_speed_of_the_recipes_request() {
    let r = rig(on_disk()).await;
    assert_eq!(
        restored_skip_rows(r, A, &fast_body(), fast_read_back()).await,
        vec![("billed".to_string(), "fast".to_string())],
        "the recipe came from a fast request on an API key"
    );
}

/// A restored recipe's skip files under the class of the seat its request ran on.
#[tokio::test]
async fn a_skip_after_a_restart_on_a_usage_based_seat_files_under_usage_based() {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        tier: Some("default_claude_zero"),
        ..on_disk()
    })
    .await;
    assert_eq!(
        restored_skip_rows(r, OAUTH, BODY, probe_answer(2_000, 0)).await,
        vec![("usage_based".to_string(), "standard".to_string())],
        "the recipe came from a request on a usage-based seat"
    );
}

/// A restored recipe's skip files under the overage its request's answer reported.
#[tokio::test]
async fn a_skip_after_a_restart_files_under_overage_where_the_recipes_request_ran_in_overage() {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        pool: PoolSpec {
            overage_policy: phoebis_store::OveragePolicy::Allow,
            ..PoolSpec::default()
        },
        tier: Some("default_claude_max_5x"),
        ..on_disk()
    })
    .await;
    assert_eq!(
        restored_skip_rows(r, OAUTH, BODY, overage_in_use_answer("true")).await,
        vec![("overage".to_string(), "standard".to_string())],
        "the recipe's request was answered with overage in use"
    );
}

/// A probe the save carries unanswered keeps what the credit of the first request after a restart reads: its coverage,
/// its entry, its model and its speed. The requests ask fast, since the upstream shares no cached prefix across speeds
/// and a probe restored at the other speed credits nothing.
#[tokio::test]
async fn a_fast_request_after_a_restart_is_credited_through_the_probe_the_save_kept_unanswered() {
    let mut r = rig(on_disk()).await;
    let fast = fast_body();
    r.up.push_credential_rule(A, "/v1/messages", fast_read_back());
    r.observe_with("main", &fast).await;
    r.up.push_credential_rule(A, "/v1/messages", fast_read_back());
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.advance(40_000);
    r.up.push_credential_rule(A, "/v1/messages", fast_read_back());
    r.observe_with("main", &fast).await;
    assert_eq!(
        r.view("main").credited_today,
        1,
        "the request at 310 s came past the first request's entry and read the entry the probe at 270 s kept"
    );
}

/// A probe the idle limit leaves pending keeps what the credit of the first request after a restart reads through the
/// save: its coverage, its entry, its model and its speed. The requests ask fast, as in the case of the probe saved
/// unanswered. `the_credit_after_a_restart_reads_its_gap_from_the_last_turn_that_answered` reads the other three
/// members of a kept probe through the save, so the speed alone is this case's own catch.
#[tokio::test]
async fn a_fast_request_after_a_restart_is_credited_through_the_probe_the_idle_limit_left_pending()
{
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        policy: KeepalivePolicy {
            max_idle_seconds: 500,
            ..RigSpec::default().policy
        },
        ..on_disk()
    })
    .await;
    let fast = fast_body();
    r.up.push_credential_rule(A, "/v1/messages", fast_read_back());
    r.observe_with("main", &fast).await;
    r.up.push_credential_rule(A, "/v1/messages", fast_read_back());
    r.advance(270_000);
    r.step().await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::IdleLimit,
        "the idle limit left the probe pending"
    );
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.advance(5_000);
    r.up.push_credential_rule(A, "/v1/messages", fast_read_back());
    r.observe_with("main", &fast).await;
    assert_eq!(
        r.view("main").credited_today,
        1,
        "the request at 545 s came past the first request's entry and inside the entry the probe at 270 s kept to 570 s"
    );
}

/// The ledger's wasted rows, once one has landed.
async fn wasted_rows(r: &Rig) -> Vec<phoebis_ledger::RollupRow> {
    let wasted_probe =
        |row: &phoebis_ledger::RollupRow| row.kind == "probe" && row.wasted_probes > 0;
    rollups(r, |rows| rows.iter().any(wasted_probe))
        .await
        .into_iter()
        .filter(wasted_probe)
        .collect()
}

/// The wasted rows of main's probe at 270 s, which `probe` answers and the save carries unanswered, once the
/// registration and main's release behind a restart settle it: main's request on `body` through `secret`, the probe, a
/// save and a restart.
async fn restored_settlement_rows(
    mut r: Rig,
    secret: &str,
    body: &str,
    probe: Respond,
) -> Vec<phoebis_ledger::RollupRow> {
    r.observe_with("main", body).await;
    r.up.push_credential_rule(secret, "/v1/messages", probe);
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.reregister().await;
    r.state("main", "released").await;
    r.engine.flush_persisted().await;
    wasted_rows(&r).await
}

/// A probe's settlement files under what its own exchange charged, so a restart between the two keeps the probe's
/// account, its funding, its band, its speed and its counts. The probe here runs on an API key and reads a prompt past
/// the long-context threshold of the shared test table `api_prices`. Its request asks fast, and its answer reports
/// uncached input, a read, an aggregate write, output and the fast speed.
#[tokio::test]
async fn a_settlement_after_a_restart_files_the_saved_probes_account_funding_band_speed_and_counts()
{
    let r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        pricing: phoebis_ledger::test_tables::api_prices(),
        ..on_disk()
    })
    .await;
    let body = BODY
        .replace("claude-sonnet-4-5", "claude-haiku-5-5")
        .replacen('{', r#"{"speed":"fast","#, 1);
    let probe = Respond::Json {
        status: 200,
        headers: vec![],
        body: br#"{"id":"msg_p","type":"message","content":[],"usage":{"input_tokens":100,"cache_read_input_tokens":2000,"cache_creation_input_tokens":300,"output_tokens":5,"speed":"fast"}}"#.to_vec(),
    };
    let settled: Vec<_> = restored_settlement_rows(r, A, &body, probe)
        .await
        .into_iter()
        .map(|row| {
            (
                row.account_id,
                row.funding,
                row.band,
                row.speed,
                [
                    row.wasted_input_tokens,
                    row.wasted_cache_read_tokens,
                    row.wasted_cache_write_5m_tokens,
                    row.wasted_output_tokens,
                ],
            )
        })
        .collect();
    assert_eq!(
        settled,
        vec![(
            "a".to_string(),
            "billed".to_string(),
            "long".to_string(),
            "fast".to_string(),
            [100, 2_000, 300, 5]
        )],
        "the probe's account a, its funding billed on an API key, its band long, since api_prices prices Claude Haiku 5.5 \
         past 1,000 prompt tokens as long and the probe's prompt is 2,400, its speed fast, and its counts of uncached \
         input, read, write and output"
    );
}

/// A plan probe's settlement files under the account tier its exchange ran under and its writes by TTL, so a restart
/// between the two keeps both.
#[tokio::test]
async fn a_settlement_after_a_restart_files_the_saved_probes_tier_and_its_split_writes() {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        tier: Some("default_claude_max_20x"),
        ..on_disk()
    })
    .await;
    let probe = Respond::Json {
        status: 200,
        headers: vec![],
        body: br#"{"id":"msg_p","type":"message","content":[],"usage":{"input_tokens":0,"cache_read_input_tokens":2000,"cache_creation_input_tokens":500,"cache_creation":{"ephemeral_5m_input_tokens":300,"ephemeral_1h_input_tokens":200},"output_tokens":0}}"#.to_vec(),
    };
    let settled: Vec<_> = restored_settlement_rows(r, OAUTH, BODY, probe)
        .await
        .into_iter()
        .map(|row| {
            (
                row.tier,
                row.wasted_cache_write_5m_tokens,
                row.wasted_cache_write_1h_tokens,
            )
        })
        .collect();
    assert_eq!(
        settled,
        vec![("default_claude_max_20x".to_string(), 300, 200)],
        "the probe wrote 300 tokens for five minutes and 200 for an hour"
    );
}

/// A probe's settlement files under the overage its own answer reported, so a restart between the two keeps it.
#[tokio::test]
async fn a_settlement_after_a_restart_files_a_probe_answered_in_overage_under_overage() {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        pool: PoolSpec {
            overage_policy: phoebis_store::OveragePolicy::Allow,
            ..PoolSpec::default()
        },
        tier: Some("default_claude_max_5x"),
        ..on_disk()
    })
    .await;
    let fundings: Vec<String> =
        restored_settlement_rows(r, OAUTH, BODY, overage_in_use_answer("true"))
            .await
            .into_iter()
            .map(|row| row.funding)
            .collect();
    assert_eq!(
        fundings,
        vec!["overage".to_string()],
        "the probe's answer reported overage in use"
    );
}

/// A probe's settlement files under the class of the seat its exchange ran on, so a restart between the two keeps it.
#[tokio::test]
async fn a_settlement_after_a_restart_files_a_seats_probe_under_usage_based() {
    const OAUTH: &str = "sk-ant-oat01-OOOO";
    let r = rig(RigSpec {
        accounts: vec![oauth("o", OAUTH, 0)],
        tier: Some("default_claude_zero"),
        ..on_disk()
    })
    .await;
    let fundings: Vec<String> = restored_settlement_rows(r, OAUTH, BODY, probe_answer(2_000, 0))
        .await
        .into_iter()
        .map(|row| row.funding)
        .collect();
    assert_eq!(
        fundings,
        vec!["usage_based".to_string()],
        "the probe ran on a usage-based seat"
    );
}

/// The idle limit keeps its probe pending with the keys it was paid under, so the sweep that settles it behind a
/// restart files its row under the key generation and the pool the probe ran under.
#[tokio::test]
async fn a_pending_probe_settled_after_a_restart_files_under_its_key_generation_and_pool() {
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        policy: KeepalivePolicy {
            max_idle_seconds: 500,
            ..RigSpec::default().policy
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    r.advance(270_000);
    r.step().await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::IdleLimit,
        "the idle limit left the probe pending"
    );
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    // The probe's entry ends at 570 s.
    r.advance(30_000);
    r.step().await;
    r.engine.flush_persisted().await;
    let keys: Vec<(i64, String)> = wasted_rows(&r)
        .await
        .into_iter()
        .map(|row| (row.key_generation, row.pool_id))
        .collect();
    assert_eq!(
        keys,
        vec![(r.generation("desktop"), "main".to_string())],
        "the probe ran under the rig's key in the pool main"
    );
}

/// A saved session of record version 2 carries a probe's dollars in place of its usage, its account tier, its
/// instant and its band, so nothing would settle its waste under the cells and the revision the probe ran at: the
/// load drops it whole.
#[tokio::test]
async fn a_saved_session_of_record_version_two_is_dropped_at_the_load() {
    let r = rig(on_disk()).await;
    let kept = serde_json::json!({
        "key_generation": r.generation("desktop"),
        "pool_id": "main",
        "canonical_model": "claude-sonnet-4-5",
        "account": "a",
        "fast": false,
        "cost": "0.0006",
        "entry_expires": NOW + 570_000,
        "kind": "oauth",
        "in_overage": false,
        "covered": false,
        "unit": "usd",
        "pending": null,
    });
    dropped_at_the_load(r, kept).await;
}

/// The rig's session as a save writes it, its main agent holding no recipe, rewritten to record version 2 with
/// `kept` as its one kept probe, then loaded by a restart: nothing comes back and nothing settles.
async fn dropped_at_the_load(r: Rig, kept: serde_json::Value) {
    r.engine.flush_persisted().await;
    let (mut sessions, mut agents) = (saved_sessions(&r), saved_agents(&r));
    assert_eq!((sessions.len(), agents.len()), (1, 1));
    let mut payload: serde_json::Value = serde_json::from_str(&agents[0].payload).unwrap();
    payload["kept"] = serde_json::json!([kept]);
    agents[0].payload = payload.to_string();
    sessions[0].record_version = 2;
    agents[0].record_version = 2;
    let mut lifecycles = r.h.store.load_engine_state().unwrap().agents;
    lifecycles[0].record_version = 2;
    r.h.store
        .save_engine_state(&EngineBatch {
            sessions,
            agents: lifecycles,
            warming_agents: agents,
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    let stats = second.stats();
    assert_eq!(
        (stats.sessions.entries, stats.sessions.agents),
        (0, 0),
        "the older session is not restored"
    );
    assert_eq!(
        (saved_sessions(&r).len(), saved_agents(&r).len()),
        (0, 0),
        "both its rows left the registry"
    );
    settle_ledger(&r, &mut 0).await;
    assert_eq!(wasted_now(&r), BTreeMap::new(), "nothing settles");
}

#[tokio::test]
async fn a_loaded_recipe_probes_warm_when_due() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    let sent = r.up.requests().len();
    r.advance(270_000);
    second.step().await;
    no_probe_running(&second).await;

    assert_eq!(
        r.up.requests().len(),
        sent + 1,
        "the restored recipe's probe reached the upstream"
    );
    let main = view_of(&second, "session", "main").unwrap();
    assert_eq!(
        (main.probes_today, main.cause),
        (1, Reason::Scheduled),
        "and read the whole prefix back: {main:?}"
    );
}

/// The kept request carries the `cc_prev_req` that the leg of its turn wrote across a restart of the engine, so the
/// probe writes that id. The relay keeps its session memory through that restart, and the memory names the turn itself.
#[tokio::test]
async fn a_probe_after_a_restart_writes_the_cc_prev_req_that_its_turn_wrote() {
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..on_disk()
    })
    .await;
    r.up.push_credential_rule(A, "/v1/messages", answered_under("req_up_0001"));
    r.observe("main").await;
    r.advance(40_000);
    r.up.push_credential_rule(A, "/v1/messages", answered_under("req_up_0002"));
    r.observe("main").await;
    let turn = String::from_utf8_lossy(&r.up.requests()[1].body).into_owned();
    assert!(
        turn.contains("cc_prev_req=req_up_0001"),
        "the second turn's line names the first: {turn}"
    );
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.advance(270_000);
    r.step().await;
    let sent = r.up.requests();
    assert_eq!(sent.len(), 3, "the two turns and the probe");
    let probe = String::from_utf8_lossy(&sent[2].body);
    assert!(probe.contains("cc_prev_req=req_up_0001"), "{probe}");
}

/// A rig of one account whose probe at 180 s answers 503 and fails, saved and restarted. The lead of 120 s puts that
/// probe 120 s ahead of the entry's end at 300 s, so the ladder's first rungs land inside the entry. The rig's engine
/// is the restarted one.
async fn a_restart_behind_a_failed_probe() -> Rig {
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        timing: KeepaliveTiming {
            lead_5m_ms: 120_000,
            ..RigSpec::default().timing
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    r.up.push_credential_rule(A, "/v1/messages", server_error());
    r.advance_attended(180_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r
}

#[tokio::test]
async fn the_next_probe_after_a_restart_waits_out_the_saved_backoff() {
    let r = a_restart_behind_a_failed_probe().await;
    assert_eq!(
        r.view("main").next_probe_at,
        Some(NOW + 210_000),
        "the probe at 180 s failed, so the next one waits the first rung of 30 s"
    );
}

#[tokio::test]
async fn a_failed_probe_after_a_restart_doubles_the_saved_backoff() {
    let mut r = a_restart_behind_a_failed_probe().await;
    r.up.push_credential_rule(A, "/v1/messages", server_error());
    r.advance(30_000);
    r.step().await;
    assert_eq!(
        r.view("main").next_probe_at,
        Some(NOW + 270_000),
        "the probe at 210 s is the second failure in a row, so its rung doubles to 60 s"
    );
}

/// The share of the jitter is drawn once per entry, at the answer that arms it, so a restart keeps the due time the
/// save planned. The draw is random, so the case reads that due time ahead of the save: a share that rounds to no
/// jitter at all puts it on the end of its range, where a restart that loses the share would plan it too.
#[tokio::test]
async fn the_next_probe_after_a_restart_keeps_the_saved_share_of_the_jitter() {
    let mut r = rig(RigSpec {
        timing: KeepaliveTiming {
            jitter_5m_ms: 60_000,
            ..RigSpec::default().timing
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    let planned = r.view("main").next_probe_at.expect("an armed recipe");
    assert!(
        (NOW + 210_000..=NOW + 270_000).contains(&planned),
        "the entry ends at 300 s, so the probe is due 30 s ahead of it less a drawn share of 60 s: {planned}"
    );
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    assert_eq!(
        r.view("main").next_probe_at,
        Some(planned),
        "the restarted engine plans the probe at the due time the save planned"
    );
}

/// Two rebuilt entries in a row end the recipe, and a restart between the two keeps the first.
#[tokio::test]
async fn a_cold_probe_after_a_restart_continues_the_saved_cold_streak() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.up.push_credential_rule(A, "/v1/messages", probe_answer(0, 2_000));
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.up.push_credential_rule(A, "/v1/messages", probe_answer(0, 2_000));
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::RepeatedColdProbe,
        "the probes at 270 s and 540 s each wrote the whole prefix"
    );
}

/// A pause withholds every probe until the next real request, and a restart is no request.
#[tokio::test]
async fn a_recipe_saved_paused_sends_no_probe_after_a_restart() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.up.push_credential_rule(A, "/v1/messages", probe_answer(1_000, 0));
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    let sent = r.up.requests().len();
    r.advance(10_000);
    r.step().await;
    assert_eq!(
        (r.up.requests().len(), r.view("main").next_probe_at),
        (sent, None),
        "the probe at 270 s read 1,000 of the 2,000 prompt tokens, which paused the recipe ahead of its entry's end at 300 s"
    );
}

/// The day's credits ride the save beside the day they count, so a restart on the day of a credit keeps it in the
/// view's count of the day.
#[tokio::test]
async fn a_restart_on_the_day_of_a_credit_keeps_the_credit_in_the_days_count() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.advance_attended(40_000).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    assert_eq!(
        r.view("main").credited_today,
        1,
        "the request at 310 s came past the first request's entry and read the entry the probe at 270 s kept"
    );
}

/// A kept-warm credit waits for the save that drops the answered probe from the agent's row. An engine that stops ahead
/// of that save sends no credit, and the next engine loads the probe as unanswered.
#[tokio::test]
async fn a_credit_that_no_save_followed_stays_off_the_ledger_and_the_load_restores_its_probe() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    r.advance_attended(40_000).await;
    r.observe("main").await;
    assert_eq!(
        r.view("main").credited_today,
        1,
        "the request at 310 s came past the first request's entry and read the entry the probe at 270 s kept"
    );
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    settle_ledger(&r, &mut 0).await;
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let credited: u64 = rows.iter().map(|row| row.kept_warm_requests).sum();
    assert_eq!(credited, 0, "no save followed the credit: {rows:?}");
    assert_eq!(
        saved_unanswered(&r, "session", "main"),
        1,
        "the registry still holds the probe that the credit answered"
    );
}

/// The day counts ride the save beside the day they count, which a request that earns no credit leaves in place, so a
/// restart after midnight reads the probe of the day before as none of the new day's.
#[tokio::test]
async fn a_restart_after_midnight_reads_no_probe_of_the_day_before_in_the_days_count() {
    let mut r = rig(on_disk()).await;
    let start = DAY - 285_000;
    let now = r.now();
    r.advance(start - now);
    r.reregister().await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    // 5 s past midnight and 290 s after the first request, inside its entry, so this request earns no credit.
    r.advance_attended(20_000).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    assert_eq!(
        r.view("main").probes_today,
        0,
        "the one probe went out 15 s before midnight"
    );
}

/// A failed turn is no evidence about the cache, so the gap a credit reads runs from the last turn that answered. The
/// save keeps that turn's instant, so a request after a restart that comes past the answered turn's entry is credited
/// though a failed turn arrived inside that entry.
#[tokio::test]
async fn the_credit_after_a_restart_reads_its_gap_from_the_last_turn_that_answered() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.advance_attended(10_000).await;
    r.engine.observe(r.observed("failed", "main", BODY));
    r.engine.observe(r.selected("failed", "a"));
    r.engine
        .observe(r.complete("failed", Outcome::Failed, None));
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.advance(30_000);
    r.observe("main").await;
    assert_eq!(
        r.view("main").credited_today,
        1,
        "the request at 310 s came 310 s after the answered turn and 30 s after the failed one"
    );
}

/// The guard's verdict on main's first request after a restart, a request on the rig's static prefix and model whose
/// chain holds `boundaries`.
async fn guard_after_a_restart(boundaries: &[&str]) -> Option<Guard> {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    let (static_hash, _) = chain_of(BODY);
    second.observe(r.observed_with(
        "next",
        "main",
        None,
        Some(&static_hash),
        boundaries,
        BODY.as_bytes(),
        "claude-sonnet-4-5",
    ));
    view_of(&second, "session", "main")
        .expect("main sent a request")
        .last_guard
}

/// The guard reads the restored recipe's last boundary, so a request after a restart that continues the chain re-arms
/// the recipe.
#[tokio::test]
async fn a_request_that_continues_the_chain_after_a_restart_rearms_the_restored_recipe() {
    let (_, boundaries) = chain_of(BODY);
    assert_eq!(
        guard_after_a_restart(&[&boundaries[0], "next"]).await,
        Some(Guard::Rearm),
        "the request's chain holds the recipe's last boundary"
    );
}

/// The guard reads the restored recipe's static prefix and model, so a fresh chain after a restart under the same
/// prefix and model starts the conversation over, where another prefix or another model would be a foreign request.
#[tokio::test]
async fn a_fresh_chain_under_the_same_prefix_and_model_after_a_restart_restarts_the_recipe() {
    assert_eq!(
        guard_after_a_restart(&["fresh"]).await,
        Some(Guard::Restart),
        "the request's chain holds none of the recipe's boundaries"
    );
}

/// A restart ends each request that was open, so a record saved while its first request waited for its selection comes
/// back with no holder and no selection on the way. It waits for the agent's next request, which arms the recipe.
#[tokio::test]
async fn a_record_restored_with_no_holder_and_no_open_request_holds_under_pin_moved_behind_a_tick()
{
    let r = rig(on_disk()).await;
    r.engine.observe(r.observed("first", "main", BODY));
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    second.step().await;
    let line = view_of(&second, "session", "main").expect("main sent a request");
    assert_eq!(
        (line.state, line.cause),
        (RecipeState::Held, Reason::PinMoved),
        "{line:?}"
    );
}

#[tokio::test]
async fn a_start_under_a_new_key_generation_leaves_one_saved_row_for_the_session() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    let old = r.generation("desktop");
    // A later holder of the key id registers the same session id, which replaces the earlier holder's session in place.
    // The operator deletes the key and creates it again, and the route reads the key off the router's snapshot, so the
    // router reloads behind the creation.
    const LATER_SECRET: &str = "phoebis-later-holder";
    let mut key = r.h.store.api_key("desktop").unwrap().unwrap();
    r.h.store.delete_api_key("desktop", "test").unwrap();
    key.secret_digest = r.h.store.api_key_digest(LATER_SECRET).to_vec();
    key.prefix = phoebis_store::key_prefix(LATER_SECRET);
    r.h.store.insert_api_key(&key, "test").unwrap();
    r.h.router.reload().await.unwrap();
    let later = r.generation("desktop");
    assert_ne!(
        later, old,
        "the key created again takes a generation of its own"
    );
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
    r.engine.flush_persisted().await;

    assert_eq!(
        saved_sessions(&r)
            .into_iter()
            .map(|s| (s.session.session_id, s.session.key_generation))
            .collect::<Vec<_>>(),
        vec![("session".to_string(), later)],
        "the earlier holder's row went as the later one's was written"
    );
    assert!(saved_agents(&r)
        .iter()
        .all(|a| a.session.key_generation == later));
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(second.stats().sessions.entries, 1);
    assert_eq!(second.sessions()[0].key_generation, later);
}

#[tokio::test]
async fn an_expired_session_leaves_the_registry_at_the_next_flush() {
    let mut r = rig(RigSpec {
        session_expiry: Duration::from_secs(600),
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_sessions(&r).len(), 1);
    r.advance(700_000);
    r.engine.expire();
    assert_eq!(r.engine.stats().sessions.entries, 0);
    r.engine.flush_persisted().await;
    assert!(saved_sessions(&r).is_empty());
    assert!(
        saved_agents(&r).is_empty(),
        "the session's agents and its recipe went with it"
    );
}

/// A request can arrive between a restart and the mod's next registration, so the saved row carries what the last
/// registration said of the session's own option: the session that holds the warming off names its cause on its row
/// after the load, and the rig's session, which holds it on and sent nothing, names none.
#[tokio::test]
async fn a_restart_keeps_what_each_sessions_registration_said_of_its_cache_warming() {
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "session_start", "session_id": "quiet", "cache_warming": false}))
        .await
        .unwrap();
    r.engine.flush_persisted().await;
    let second = r.restart().await;
    second.load_persisted().await;
    let causes: BTreeMap<String, Option<Reason>> = second
        .sessions()
        .into_iter()
        .map(|view| (view.session_id, view.keepalive.cause))
        .collect();
    assert_eq!(
        causes,
        BTreeMap::from([
            ("quiet".to_string(), Some(Reason::SessionOptedOut)),
            ("session".to_string(), None)
        ])
    );
}

/// A registration that turns the session's warming off drops the held prompt behind an answer that the mod takes as
/// done. It asks for a save of its own even where its list names every kind and so files no leave: a crash ahead of
/// the next periodic save would otherwise load the prompt back with the warming on.
#[tokio::test]
async fn a_registration_that_turns_the_warming_off_saves_the_drop_of_the_held_prompt() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    // The registry holds the prompt and the warming on, as a crash behind the registration would leave them.
    r.engine.flush_persisted().await;
    r.event(json!({"event": "session_start", "cache_warming": false}))
        .await
        .unwrap();
    // The rig's two flushes and the one above stand ahead of it. The bound is the failure path alone: a passing run
    // meets the registration's save at once.
    tokio::time::timeout(Duration::from_secs(10), r.engine.persist_reached(4, 4))
        .await
        .expect("the registration asks for a save");
    // The signal fires as the save reads its batch, so the case reads the registry for its landing and runs no save.
    wait_for(Duration::from_secs(10), || {
        saved_of(&r.h.store, "session", "main").filter(|saved| saved["current"].is_null())
    })
    .await;
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        (
            second.sessions()[0].keepalive.cause,
            recipe_agents(&second, "desktop", "session"),
            second.stats().warming.retained_bytes
        ),
        (Some(Reason::SessionOptedOut), Vec::<String>::new(), 0),
        "the load reads the session's option off and no prompt held"
    );
}

#[tokio::test]
async fn a_session_whose_main_agent_cannot_be_read_is_dropped_whole() {
    let mut r = rig(on_disk()).await;
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    r.observe("main").await;
    r.observe("sub").await;
    r.engine.flush_persisted().await;
    let damaged = registry(&r)
        .execute(
            "UPDATE keepalive_agents SET payload = 'unreadable' WHERE agent_id = 'main'",
            [],
        )
        .unwrap();
    assert_eq!(damaged, 1);
    let second = r.restart().await;
    second.load_persisted().await;

    let stats = second.stats();
    assert_eq!(
        (
            stats.sessions.entries,
            stats.sessions.agents,
            stats.warming.retained_bytes
        ),
        (0, 0, 0),
        "no session comes back without the main agent its reports name"
    );
    assert_eq!(
        (saved_sessions(&r).len(), saved_agents(&r).len()),
        (0, 0),
        "and its rows, the subagent's with it, are gone"
    );
}

#[tokio::test]
async fn an_agent_whose_warming_row_is_of_an_older_version_leaves_with_its_other_row_and_takes_mains_session(
) {
    let r = rig(on_disk()).await;
    let mut warming =
        r.h.store
            .load_engine_state()
            .unwrap()
            .warming_agents
            .into_iter()
            .find(|row| row.session.session_id == "session" && row.agent_id == "main")
            .expect("the registration's save holds main's row");
    warming.record_version = 2;
    r.h.store
        .save_engine_state(&EngineBatch {
            warming_agents: vec![warming],
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    assert!(
        second.sessions().is_empty(),
        "main goes, and its session with it"
    );
    let state = r.h.store.load_engine_state().unwrap();
    assert_eq!(
        (
            state.sessions.len(),
            state.agents.len(),
            state.warming_agents.len()
        ),
        (0, 0, 0),
        "the session's row and both of main's rows left the registry"
    );
}

#[tokio::test]
async fn an_agent_beside_main_whose_session_engine_row_is_of_an_older_version_leaves_with_its_warming_row_and_the_session_stays(
) {
    let mut r = rig(on_disk()).await;
    agent_start(&mut r, "sub").await.unwrap();
    r.engine.flush_persisted().await;
    let mut lifecycle =
        r.h.store
            .load_engine_state()
            .unwrap()
            .agents
            .into_iter()
            .find(|row| row.session.session_id == "session" && row.agent_id == "sub")
            .expect("the flush saved the subagent's row");
    lifecycle.record_version = 2;
    r.h.store
        .save_engine_state(&EngineBatch {
            agents: vec![lifecycle],
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    let state = r.h.store.load_engine_state().unwrap();
    assert_eq!(
        (
            state
                .sessions
                .iter()
                .map(|row| row.session.session_id.as_str())
                .collect::<Vec<_>>(),
            state
                .agents
                .iter()
                .map(|row| row.agent_id.as_str())
                .collect::<Vec<_>>(),
            state
                .warming_agents
                .iter()
                .map(|row| row.agent_id.as_str())
                .collect::<Vec<_>>()
        ),
        (vec!["session"], vec!["main"], vec!["main"]),
        "both of the subagent's rows left the registry, and the session's row and main's two rows stand"
    );
    assert_eq!(
        second
            .sessions()
            .into_iter()
            .map(|view| (
                view.session_id,
                view.lifecycles.into_keys().collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        vec![("session".to_string(), vec!["main".to_string()])],
        "the session restores with main alone"
    );
}

#[tokio::test]
async fn an_agent_beside_main_with_its_warming_row_alone_leaves_the_registry_and_the_session_stays()
{
    let r = rig(on_disk()).await;
    let main =
        r.h.store
            .load_engine_state()
            .unwrap()
            .warming_agents
            .into_iter()
            .find(|row| row.session.session_id == "session" && row.agent_id == "main")
            .expect("the registration's save holds main's row");
    // A warming row whose agent holds no row of the session engine, with a sealed prompt that leaves with it.
    r.h.store
        .save_engine_state(&EngineBatch {
            warming_agents: vec![KeepaliveAgentRow {
                agent_id: "worker".into(),
                body_write: BodyWrite::Seal(b"{\"messages\":[]}".to_vec().into()),
                body_size: 15,
                ..main
            }],
            ..EngineBatch::default()
        })
        .unwrap();
    let second = r.restart().await;
    second.load_persisted().await;
    let state = r.h.store.load_engine_state().unwrap();
    assert_eq!(
        (
            state
                .sessions
                .iter()
                .map(|row| row.session.session_id.as_str())
                .collect::<Vec<_>>(),
            state
                .agents
                .iter()
                .map(|row| row.agent_id.as_str())
                .collect::<Vec<_>>(),
            state
                .warming_agents
                .iter()
                .map(|row| row.agent_id.as_str())
                .collect::<Vec<_>>()
        ),
        (vec!["session"], vec!["main"], vec!["main"]),
        "the lone row left the registry, and the session's row and main's two rows stand"
    );
    assert_eq!(
        second
            .sessions()
            .into_iter()
            .map(|view| (
                view.session_id,
                view.lifecycles.into_keys().collect::<Vec<_>>()
            ))
            .collect::<Vec<_>>(),
        vec![("session".to_string(), vec!["main".to_string()])],
        "the session restores with main alone"
    );
}

/// Lands a marker row and waits for it. The ledger writes its records in order, so everything queued before the marker
/// has landed once it shows, and a negative read after it proves a write did not happen rather than that it had not
/// happened yet. `marks` counts the markers this test landed so far.
async fn settle_ledger(r: &Rig, marks: &mut u64) {
    *marks += 1;
    r.ledger.record(Record::Keepalive(KeepaliveDelta {
        at: NOW,
        key_id: "desktop".into(),
        pool_id: "main".into(),
        account_id: "a".into(),
        canonical_model: "marker".into(),
        kind: "marker".into(),
        probes_skipped: 1,
        ..Default::default()
    }));
    let want = *marks;
    wait_for(Duration::from_secs(30), || {
        let rows =
            r.db.read_blocking(|c| {
                read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        let landed: u64 = rows
            .iter()
            .filter(|row| row.kind == "marker")
            .map(|row| row.probes_skipped)
            .sum();
        (landed == want).then_some(())
    })
    .await;
}

/// `settle_ledger` on the test thread's own clock, for a wait inside the held registry, and kept going until at least
/// `hold` has passed. The case calling it runs `multi_thread`, so its body runs on the thread that called `block_on`
/// while the ledger writer runs on the workers, and a tokio timer inside the hold can stall while a worker blocks on
/// the store's mutex.
fn settle_ledger_in_hold(r: &Rig, marks: &mut u64, hold: Duration) {
    let since = Instant::now();
    *marks += 1;
    r.ledger.record(Record::Keepalive(KeepaliveDelta {
        at: NOW,
        key_id: "desktop".into(),
        pool_id: "main".into(),
        account_id: "a".into(),
        canonical_model: "marker".into(),
        kind: "marker".into(),
        probes_skipped: 1,
        ..Default::default()
    }));
    let want = *marks;
    let deadline = Duration::from_secs(30);
    loop {
        let rows =
            r.db.read_blocking(|c| {
                read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        let landed: u64 = rows
            .iter()
            .filter(|row| row.kind == "marker")
            .map(|row| row.probes_skipped)
            .sum();
        if landed == want && since.elapsed() >= hold {
            return;
        }
        assert!(
            since.elapsed() < deadline,
            "the marker never landed within {deadline:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The wasted probes the ledger holds right now, by reason, read once.
fn wasted_now(r: &Rig) -> BTreeMap<String, u64> {
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let mut reasons: BTreeMap<String, u64> = BTreeMap::new();
    for row in rows.iter().filter(|row| row.kind == "probe") {
        for (reason, count) in &row.wasted_probe_reasons {
            *reasons.entry(reason.clone()).or_default() += count;
        }
    }
    reasons
}

/// Ticks `engine` at every due probe and at least every half minute until `end`, the clock moved on the rig with no
/// heartbeat: the engine is a restarted one, whose session the mod has not re-adopted.
async fn tick_until(r: &Rig, engine: &Arc<Engine>, end: i64) {
    while r.now() < end {
        let now = r.now();
        let due = engine
            .sessions()
            .iter()
            .filter_map(|session| session.keepalive.next_probe_at)
            .filter(|due| *due > now)
            .min();
        let next = due.unwrap_or(end).min(now + MINUTE / 2).min(end);
        r.advance(next - now);
        engine.step().await;
        no_probe_running(engine).await;
    }
}

/// A restart must not end a park the mod is about to re-adopt. The save said the session was attended, and the ticks
/// after the load read it so for one lease length, until the mod registers it again or the window ends. The session
/// itself comes back silent, so the mod's heartbeat still answers `instance_ended` and the registration follows.
#[tokio::test]
async fn a_restored_park_past_the_idle_window_survives_one_lease_length_and_ends_at_the_windows_end_unregistered(
) {
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 600,
            max_parked_seconds: Some(7_200),
            ..KeepalivePolicy::default()
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    let start = r.now();
    r.report(parked_until(start + 2 * 3_600_000)).await.unwrap();
    // Fifteen minutes into the park, past the ten-minute idle window, probed at every due time under the parked
    // ceiling with the lease renewed.
    let end = start + 15 * MINUTE;
    while r.now() < end {
        let now = r.now();
        let due = r
            .engine
            .sessions()
            .iter()
            .filter_map(|session| session.keepalive.next_probe_at)
            .filter(|due| *due > now)
            .min();
        let next = due.unwrap_or(end).min(now + MINUTE / 2).min(end);
        r.advance_attended(next - now).await;
        r.step().await;
    }
    assert_eq!(
        recipe_agents(&r.engine, "desktop", "session"),
        vec!["main".to_string()],
        "the parked recipe is still probed before the restart"
    );
    r.engine.flush_persisted().await;

    let second = r.restart().await;
    second.load_persisted().await;
    let loaded = r.now();
    second.step().await;
    let main = view_of(&second, "session", "main").unwrap();
    assert_eq!(
        (recipe_agents(&second, "desktop", "session"), main.cause),
        (vec!["main".to_string()], Reason::Scheduled),
        "the first tick after the load keeps the park: {main:?}"
    );
    assert_eq!(
        second.sessions()[0].companion,
        CompanionState::Silent,
        "the session itself comes back silent, for the mod's heartbeat to re-adopt it"
    );
    tick_until(&r, &second, loaded + LEASE_MS - 1).await;
    assert_eq!(
        recipe_agents(&second, "desktop", "session"),
        vec!["main".to_string()],
        "still probed a millisecond before the window's end"
    );
    tick_until(&r, &second, loaded + LEASE_MS).await;
    let main = view_of(&second, "session", "main").unwrap();
    assert_eq!(
        (
            recipe_agents(&second, "desktop", "session"),
            main.cause,
            second.stats().warming.retained_bytes
        ),
        (Vec::new(), Reason::IdleLimit, 0),
        "no registration came, so the silent session's idle window applies at the window's end: {main:?}"
    );
}

#[tokio::test]
async fn a_restored_both_park_keeps_its_deadline_and_its_wake() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    let deadline = r.now() + 10 * MINUTE;
    let wake = r.now() + 60 * MINUTE;
    r.report(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "both",
        "deadline": deadline,
        "wake_at": wake
    }))
    .await
    .unwrap();
    r.engine.flush_persisted().await;

    let second = r.restart().await;
    second.load_persisted().await;
    second.step().await;
    let main = view_of(&second, "session", "main").unwrap();
    assert_eq!(
        (
            main.agent_state,
            main.park_kind,
            main.deadline,
            main.wake_at
        ),
        (
            Lifecycle::Parked,
            Some(ParkKind::Both),
            Some(deadline),
            Some(wake)
        ),
        "the restored both park keeps its deadline and its wake: {main:?}"
    );
}

/// A row an earlier build saved can hold a wake on a background park or a deadline on a scheduled one, and the load
/// keeps each part only where the park's kind takes it, so the registration's answer carries no stray part.
#[tokio::test]
async fn a_restored_park_drops_a_saved_part_its_kind_does_not_take() {
    let mut r = rig(on_disk()).await;
    let worker = r
        .event(json!({"event": "agent_start", "agent_id": "worker"}))
        .await
        .unwrap()
        .request_generation;
    let main = r.event(heartbeat()).await.unwrap().request_generation;
    let wake = r.now() + 10 * MINUTE;
    let deadline = r.now() + 60 * MINUTE;
    r.event(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "background",
        "deadline": deadline,
        "request_generation": main
    }))
    .await
    .unwrap();
    r.event(json!({
        "event": "state",
        "agent_id": "worker",
        "state": "parked",
        "park_kind": "scheduled",
        "wake_at": wake,
        "request_generation": worker
    }))
    .await
    .unwrap();
    r.engine.flush_persisted().await;
    let saved = r.h.store.load_engine_state().unwrap().agents;
    let with_stray = |agent: &str, member: &str, at: i64| {
        let mut row = saved
            .iter()
            .find(|row| row.agent_id == agent)
            .unwrap_or_else(|| panic!("no saved row for {agent}"))
            .clone();
        let mut payload: serde_json::Value = serde_json::from_str(&row.payload).unwrap();
        payload[member] = at.into();
        row.payload = payload.to_string();
        row
    };
    r.h.store
        .save_engine_state(&EngineBatch {
            agents: vec![
                with_stray("main", "wake_at", wake),
                with_stray("worker", "deadline", deadline),
            ],
            ..EngineBatch::default()
        })
        .unwrap();
    r.engine = r.restart().await;
    r.engine.load_persisted().await;

    let parks: Vec<(
        String,
        serde_json::Value,
        serde_json::Value,
        serde_json::Value,
    )> = r
        .reregister()
        .await
        .agents
        .expect("a registration answers the session's agents")
        .into_iter()
        .map(|agent| {
            let answered = serde_json::to_value(&agent).unwrap();
            (
                agent.agent_id,
                answered["park_kind"].clone(),
                answered["deadline"].clone(),
                answered["wake_at"].clone(),
            )
        })
        .collect();
    assert_eq!(
        parks,
        vec![
            (
                "main".to_string(),
                serde_json::json!("background"),
                serde_json::json!(deadline),
                serde_json::Value::Null
            ),
            (
                "worker".to_string(),
                serde_json::json!("scheduled"),
                serde_json::Value::Null,
                serde_json::json!(wake)
            ),
        ],
        "each restored park keeps the parts its kind takes"
    );
}

/// A park that ended without a request restarts main's idle window, and the ticks inside the restored lease read the
/// window from that end where it is later than main's last request.
#[tokio::test]
async fn the_idle_window_after_a_restart_runs_from_the_saved_end_of_mains_park() {
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 600,
            ..KeepalivePolicy::default()
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    r.report(parked_until(NOW + 500_000)).await.unwrap();
    r.advance_attended(270_000).await;
    r.step().await;
    // The deadline passes at 500 s, so this tick ends the park.
    r.advance_attended(240_000).await;
    r.step().await;
    // The probe of the tick at 540 s keeps the entry alive past the restart at 620 s.
    r.advance_attended(30_000).await;
    r.step().await;
    r.advance_attended(80_000).await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::Scheduled,
        "620 s after the request and 110 s after the park's end at 510 s, inside the window of 600 s from the end alone"
    );
}

/// The ticks inside the restored lease read main's idle window as an attended session's, from main's own last
/// activity.
#[tokio::test]
async fn the_idle_window_after_a_restart_runs_from_mains_saved_last_request() {
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 600,
            ..KeepalivePolicy::default()
        },
        ..on_disk()
    })
    .await;
    // The request comes a full window past the instant 0, so a window read from that instant has ended whatever
    // instant the rig's clock starts at.
    r.advance_attended(600_000).await;
    r.observe("main").await;
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::Scheduled,
        "the request came at the restart's instant, inside the window of 600 s"
    );
}

// The test's body runs apart from the workers and waits on the flush counts, as `on_own_thread` explains.
/// The settlements of the recipes a load ends reach the registry before the ledger: the cleared agent is saved first,
/// so a crash between the two leaves the probe's wasted row unwritten rather than written twice by the next load.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_loads_settlement_reaches_the_ledger_only_once_the_registry_holds_the_cleared_agent() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    // The router is down past the entry's expiry, so the load ends the recipe and settles its probe as expired.
    r.advance(400_000);
    let second = r.restart().await;
    let held = registry(&r);
    held.execute_batch("BEGIN IMMEDIATE").unwrap();
    let engine = second.clone();
    let load = on_own_thread(async move { engine.load_persisted().await });
    // The load's save has read its batch and waits on the held registry.
    second.persist_reached(1, 1).await;
    let mut marks = 0;
    settle_ledger_in_hold(&r, &mut marks, Duration::ZERO);
    assert_eq!(
        wasted_now(&r),
        BTreeMap::new(),
        "nothing reaches the ledger while the registry still holds the probe"
    );
    // The pause is the hold across one catalog refresh tick (every 20 ms in the rig), so a wait in the hold that runs
    // on tokio's timer fails the case on every run rather than by chance.
    settle_ledger_in_hold(&r, &mut marks, Duration::from_millis(60));
    held.execute_batch("COMMIT").unwrap();
    load.join().unwrap();
    assert_eq!(
        saved_field(&r, "session", "main", "unanswered"),
        serde_json::json!([]),
        "the load's save landed once the registry was free"
    );
    assert_eq!(
        wasted(&r, 1).await,
        BTreeMap::from([("expired".to_string(), 1)]),
        "the settlement follows the landed save"
    );
    assert_eq!(
        (
            saved_field(&r, "session", "main", "unanswered"),
            saved_field(&r, "session", "main", "reason")
        ),
        (
            serde_json::json!([]),
            serde_json::json!("expired_at_restart")
        )
    );
    // A later load finds the probe settled, so the row is counted once.
    let third = r.restart().await;
    third.load_persisted().await;
    third.flush_persisted().await;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(wasted_now(&r), BTreeMap::from([("expired".to_string(), 1)]));
}

/// A save that fails at the load holds the settlements back: the ledger learns of a wasted probe only from the flush
/// whose save dropped it from the agent, so a restart before that counts it once at most.
#[tokio::test]
async fn a_loads_settlement_waits_out_a_failed_save_and_goes_out_with_the_save_that_lands() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    // The router is down past the entry's expiry, and the registry refuses every agent row when it comes back.
    r.advance(400_000);
    let conn = registry(&r);
    conn.execute_batch(
        "CREATE TRIGGER refuse_insert BEFORE INSERT ON keepalive_agents BEGIN SELECT RAISE(ABORT, 'refused'); END; \
         CREATE TRIGGER refuse_update BEFORE UPDATE ON keepalive_agents BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    let mut marks = 0;
    let second = r.restart().await;
    second.load_persisted().await;
    assert_eq!(
        view_of(&second, "session", "main").map(|main| main.cause),
        Some(Reason::ExpiredAtRestart)
    );
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::new(),
        "a save that failed sends nothing to the ledger"
    );
    // A second flush that fails holds them as the first did.
    second.flush_persisted().await;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::new(),
        "a second failed save sends nothing either"
    );
    // The process dies before another save: the next one finds the probe still unanswered in the registry.
    let third = r.restart().await;
    third.load_persisted().await;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(wasted_now(&r), BTreeMap::new());
    conn.execute_batch("DROP TRIGGER refuse_insert; DROP TRIGGER refuse_update;")
        .unwrap();
    third.flush_persisted().await;
    assert_eq!(
        wasted(&r, 1).await,
        BTreeMap::from([("expired".to_string(), 1)]),
        "the settlement goes out with the save that lands"
    );
    assert_eq!(
        saved_field(&r, "session", "main", "unanswered"),
        serde_json::json!([])
    );
    let fourth = r.restart().await;
    fourth.load_persisted().await;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::from([("expired".to_string(), 1)]),
        "a later load finds the probe settled"
    );
}

/// The idle limit's pending probe settles at its entry's end only once the registry holds the agent without it, as a
/// load's settlements do: a save that fails sends nothing to the ledger, so a restart that restores the probe and
/// lapses it again counts it once.
#[tokio::test]
async fn a_lapsed_pending_probe_reaches_the_ledger_once_across_a_failed_save_and_a_restart() {
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        policy: KeepalivePolicy {
            max_idle_seconds: 500,
            ..RigSpec::default().policy
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    r.advance(270_000);
    r.step().await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::IdleLimit,
        "the idle limit left the probe pending"
    );
    r.engine.flush_persisted().await;
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    let agents = saved_agents(&r);
    let payload: serde_json::Value = serde_json::from_str(&agents[0].payload).unwrap();
    let lapse = payload["kept"][0]["entry_expires"]
        .as_i64()
        .expect("the pending probe's entry");
    // The registry refuses every agent row from here on, so no save drops the probe.
    let conn = registry(&r);
    conn.execute_batch(
        "CREATE TRIGGER refuse_insert BEFORE INSERT ON keepalive_agents BEGIN SELECT RAISE(ABORT, 'refused'); END; \
         CREATE TRIGGER refuse_update BEFORE UPDATE ON keepalive_agents BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    // The sweep at the entry's end settles the probe, and the settlement waits for a save that lands.
    r.advance(lapse - r.now());
    r.step().await;
    r.engine.flush_persisted().await;
    // The process dies before another save: the next one restores the probe still pending in the registry.
    let second = r.restart().await;
    second.load_persisted().await;
    second.step().await;
    conn.execute_batch("DROP TRIGGER refuse_insert; DROP TRIGGER refuse_update;")
        .unwrap();
    second.flush_persisted().await;
    let mut marks = 0;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::from([("idle_limit".to_string(), 1)]),
        "one settlement, with the save that dropped the probe"
    );
}

/// Main's probe, due 270 s after its request, lands and a save carries it on main's row, so a settlement of it has a
/// saved probe to wait for. Its entry ends 570 s after the request.
async fn a_saved_probe_on_main(r: &mut Rig) {
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_unanswered(r, "session", "main"), 1);
}

/// The registry refuses every agent row until `waits_for_the_save_that_lands` drops the triggers, so no save drops the
/// probe before then.
fn refuse_agent_rows(r: &Rig) -> rusqlite::Connection {
    let conn = registry(r);
    conn.execute_batch(
        "CREATE TRIGGER refuse_insert BEFORE INSERT ON keepalive_agents BEGIN SELECT RAISE(ABORT, 'refused'); END; \
         CREATE TRIGGER refuse_update BEFORE UPDATE ON keepalive_agents BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    conn
}

/// The settlement of main's saved probe under `label` stays off the ledger while the registry refuses the save, and
/// goes out once with the save that lands.
async fn waits_for_the_save_that_lands(r: &Rig, conn: &rusqlite::Connection, label: &str) {
    r.engine.flush_persisted().await;
    let mut marks = 0;
    settle_ledger(r, &mut marks).await;
    assert_eq!(
        wasted_now(r),
        BTreeMap::new(),
        "a save that failed sends nothing to the ledger"
    );
    conn.execute_batch("DROP TRIGGER refuse_insert; DROP TRIGGER refuse_update;")
        .unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        wasted(r, 1).await,
        BTreeMap::from([(label.to_string(), 1)]),
        "the settlement goes out with the save that lands"
    );
}

/// A release settles the saved probe of the recipe it discards, and the settlement waits for the save that drops the
/// probe from main's row, so a stop between the two loads the probe back and settles it once.
#[tokio::test]
async fn a_discarded_recipes_probe_reaches_the_ledger_behind_the_save_that_drops_it() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    a_saved_probe_on_main(&mut r).await;
    let conn = refuse_agent_rows(&r);
    r.state("main", "released").await;
    waits_for_the_save_that_lands(&r, &conn, "released").await;
}

/// A request that arrives past the probe's entry decides the saved probe as expired at its completion, and the
/// settlement waits for the save that drops the probe from main's row.
#[tokio::test]
async fn a_probe_that_a_completed_request_decides_reaches_the_ledger_behind_the_save() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    a_saved_probe_on_main(&mut r).await;
    let conn = refuse_agent_rows(&r);
    // No tick runs ahead of the request, so no lapse settles the probe before the completion decides it.
    r.advance_attended(400_000).await;
    r.observe("main").await;
    waits_for_the_save_that_lands(&r, &conn, "expired").await;
}

/// The tick past the probe's entry lapses the recipe and writes its saved probe off as expired, and the settlement
/// waits for the save that drops the probe from main's row.
#[tokio::test]
async fn a_lapsed_recipes_probe_reaches_the_ledger_behind_the_save() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    a_saved_probe_on_main(&mut r).await;
    let conn = refuse_agent_rows(&r);
    r.advance_attended(400_000).await;
    r.step().await;
    waits_for_the_save_that_lands(&r, &conn, "expired").await;
}

/// The tick that begins a hold under the horizon writes the saved probe off, and the settlement waits for the save that
/// drops the probe from main's row. The idle window closes 300 s after the request and the wake lies past the horizon
/// of one hour, while the probe's entry still lives, so the tick 330 s in holds the recipe rather than lapsing it.
#[tokio::test]
async fn a_held_probes_write_off_reaches_the_ledger_behind_the_save() {
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy {
            max_idle_seconds: 300,
            scheduled_horizon_seconds: Some(3_600),
            ..RigSpec::default().policy
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    let wake = r.now() + 72 * 60 * MINUTE;
    r.report(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "scheduled",
        "wake_at": wake
    }))
    .await
    .unwrap();
    a_saved_probe_on_main(&mut r).await;
    let conn = refuse_agent_rows(&r);
    r.advance_attended(60_000).await;
    r.step().await;
    waits_for_the_save_that_lands(&r, &conn, "horizon").await;
}

/// A paused recipe keeps its own reason under the horizon, so the tick that holds it writes its saved probe off with no
/// change of reason, and the save that lands drops the probe from main's row. The probe at 270 s reads 1,000 of the
/// 2,000 prompt tokens, which pauses the recipe, and the tick at 290 s falls past the idle window of 280 s and before
/// the request's entry ends at 300 s.
#[tokio::test]
async fn a_paused_recipes_write_off_under_the_horizon_leaves_no_probe_for_a_restart_to_settle() {
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy {
            max_idle_seconds: 280,
            scheduled_horizon_seconds: Some(3_600),
            ..RigSpec::default().policy
        },
        ..on_disk()
    })
    .await;
    r.observe("main").await;
    let wake = r.now() + 72 * 60 * MINUTE;
    r.report(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "scheduled",
        "wake_at": wake
    }))
    .await
    .unwrap();
    r.up.push_credential_rule(A, "/v1/messages", probe_answer(1_000, 0));
    r.advance_attended(270_000).await;
    r.step().await;
    r.engine.flush_persisted().await;
    assert_eq!(saved_unanswered(&r, "session", "main"), 1);
    r.advance_attended(20_000).await;
    r.step().await;
    assert_eq!(
        r.view("main").cause,
        Reason::PartialCacheCoverage,
        "the paused recipe keeps its reason"
    );
    r.engine.flush_persisted().await;
    assert_eq!(
        wasted(&r, 1).await,
        BTreeMap::from([("horizon".to_string(), 1)])
    );
    // The router is down past the probe's entry, so a load that found the probe would settle it as expired.
    r.advance(400_000);
    let second = r.restart().await;
    second.load_persisted().await;
    second.flush_persisted().await;
    let mut marks = 0;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::from([("horizon".to_string(), 1)]),
        "the probe is settled once"
    );
}

/// Main parked on a wake 40.5 minutes out, held under a horizon of 20 minutes once its idle window of 20 minutes ends,
/// with the stop sent. A restart keeps the saved `horizon` reason and the router's stopped pin but not the engine's
/// mark of the sent stop, so the reason alone lifts the stop where the wake comes inside the horizon.
#[tokio::test]
async fn a_horizon_stop_sent_ahead_of_a_restart_lifts_where_the_wake_comes_inside_the_horizon() {
    let mut r = rig(RigSpec {
        policy: KeepalivePolicy {
            max_idle_seconds: 1_200,
            scheduled_horizon_seconds: Some(1_200),
            ..RigSpec::default().policy
        },
        ..RigSpec::default()
    })
    .await;
    r.observe("main").await;
    let start = r.now();
    r.report(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "scheduled",
        "wake_at": start + 40 * MINUTE + 30_000
    }))
    .await
    .unwrap();
    tick_to(&mut r, start + 20 * MINUTE).await;
    assert_eq!(r.view("main").cause, Reason::Horizon);
    r.engine.flush_persisted().await;
    r.engine = r.restart().await;
    r.engine.load_persisted().await;
    r.reregister().await;
    tick_to(&mut r, start + 20 * MINUTE + 30_000).await;
    let pin =
        r.h.router
            .pins()
            .await
            .unwrap()
            .into_iter()
            .find(|pin| pin.agent_id == "main")
            .expect("main's pin");
    assert_eq!(
        (r.view("main").cause, pin.keepalive_stopped),
        (Reason::Scheduled, false),
        "the wake inside the horizon lifts the hold and its stop"
    );
}

/// The registry refuses the shutdown's save, so main's row still holds the released probe and the next start settles
/// it. A flush behind the close sends nothing to the ledger, so the probe counts once.
#[tokio::test]
async fn a_flush_behind_a_shutdown_whose_save_failed_sends_no_settlement() {
    let mut r = rig(on_disk()).await;
    r.observe("main").await;
    a_saved_probe_on_main(&mut r).await;
    refuse_agent_rows(&r);
    r.state("main", "released").await;
    r.engine.shutdown().await;
    let mut marks = 0;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::new(),
        "the shutdown's save failed and sent nothing to the ledger"
    );
    r.engine.flush_persisted().await;
    settle_ledger(&r, &mut marks).await;
    assert_eq!(
        wasted_now(&r),
        BTreeMap::new(),
        "a flush behind the close sends nothing to the ledger"
    );
}

/// A save that fails keeps the roll's cutoff, so the dropped day's counters stay in the registry until the save that
/// lands carries the purge.
#[tokio::test]
async fn a_failed_save_keeps_the_purge_for_the_save_that_lands() {
    let mut r = rig(one_day_retained(on_disk())).await;
    let dropped = the_only_day_rolled_off(&mut r).await;
    let conn = registry(&r);
    conn.execute_batch(
        "CREATE TRIGGER refuse_delete BEFORE DELETE ON keepalive_idle_returns \
         BEGIN SELECT RAISE(ABORT, 'refused'); END;",
    )
    .unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_days(&r),
        BTreeSet::from([dropped]),
        "the failed save purged nothing"
    );
    conn.execute_batch("DROP TRIGGER refuse_delete;").unwrap();
    r.engine.flush_persisted().await;
    assert_eq!(
        saved_days(&r),
        BTreeSet::new(),
        "the save that lands carries the purge"
    );
}
