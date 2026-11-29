//! Builders shared by the admin API tests.
//!
//! Each integration test binary compiles this module separately, so a helper only one binary uses looks dead to
//! the other.
#![allow(dead_code)]

use axum::body::Body;
use axum::http::{Request, Response, StatusCode};
use axum::Router;
use fake_upstream::{wait_for, FakeUpstream, Respond, Rule};
use http_body_util::BodyExt;
use phoebis_admin::{
    router, AdminState, Claims, EngineFacts, FeaturesView, OldTotals, PairingVault, Readiness,
    Sessions, SettingsView, TlsReload,
};
use phoebis_attention::{Attention, AttentionHandles, AttentionParts, TlsPairs};
use phoebis_bus::Bus;
use phoebis_ledger::{
    spawn as spawn_ledger, AttemptRecord, Ledger, LedgerConfig, LedgerDb, Metrics, PlanTables,
    PriceRevisions, Pricing, Record, RequestRecord, BATCH_RETRY_HOLD,
};
use phoebis_oauth::{Clock, CredentialManager, PairingSessions, UsageService};
use phoebis_profile::{
    claude_code_2_1_310_linux_x64,
    fixtures::{control_response, ControlFixture},
};
use phoebis_relay::{AccountingSource, CatalogService, Limits, Relay, UpstreamGzip};
use phoebis_routing::{spawn, RouterConfig, RouterHandle, SharePricer};
use phoebis_session_engine::{Engine, EngineParts, KeepaliveLimits, KeepaliveTiming, SessionCaps};
use phoebis_store::{
    AccountKind, AccountRow, AccountState, AttemptOutcome, Identity, NewBundle, PinBurn,
    RefreshAttempt, Secret, StorageKey, Store,
};
use phoebis_transport::{
    connector_builder,
    control::{ControlClient, ResolveFuture, Resolver},
    pool::Pool,
    trust_extra_ca, Plane,
};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

/// The account uuid every control fixture names.
pub const ACCOUNT_UUID: &str = "00000000-0000-4000-8000-000000000001";

/// The key stored on the API-key account, which the verify test expects to see on the wire.
pub const API_KEY: &str = "sk-ant-api03-PLACEHOLDER";

/// Unix milliseconds every clock in these tests reports, so no deadline moves under a test: 2026-10-11 12:16:40 UTC,
/// inside the price list's 2026-10-08 revision and the cost model's latest, so the routes read the shipped tables in
/// force and hold the price list's 2026-11-09 revision as pending. It sits off the hour boundary, so a 24-hour range
/// touches 25 hour buckets and a seed an hour back lands in the hour before the clock's own.
pub const NOW: i64 = 1_791_721_000_000;

/// The build every harness names, so the captured answers read the same commit on any head.
pub const FIXTURE_BUILD_COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// The prefix of the fake's rule for the usage read in the client's shape, which carries the limit resets. The plain
/// usage read's rule keeps `/api/oauth/usage`, so a test switches either one alone.
pub const LIMIT_RESETS_PATH: &str = "/api/oauth/usage?cedar_ember=1";

/// The prefix of the fake's rule for a limit reset claim, which the organization's id follows.
pub const CLAIM_PATH: &str = "/api/organizations/";

/// The first instant of the UTC calendar month after the one `NOW` falls in, where a monthly budget's period ends.
/// Spelled as a literal so the readers compare the relay's month arithmetic against a hand-computed instant.
pub fn month_end() -> i64 {
    1_793_491_200_000
}

/// The clock that reads `cell`, so a store opened over it stamps the instants that its harness steps.
pub fn clock_of(cell: &Arc<AtomicI64>) -> Clock {
    let c = cell.clone();
    Arc::new(move || c.load(Ordering::SeqCst))
}

const BODY_CAPTURE_MAX_HOURS: u32 = 72;

/// The bound the relay harness gives discovery too, so a fake that never answers cannot hang the suite.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// Everything `app_with` builds. A test reaching past the HTTP surface takes what it needs rather than
/// every helper growing another tuple slot.
struct Parts {
    app: Router,
    attention: Arc<Attention>,
    attention_handles: AttentionHandles,
    bus: Bus,
    claims: Arc<Claims>,
    clock_cell: Arc<AtomicI64>,
    db: Arc<LedgerDb>,
    keepalive: Arc<Engine>,
    ledger: Ledger,
    manager: Arc<CredentialManager>,
    pairing: Arc<PairingSessions>,
    pricing: Arc<Pricing>,
    relay: Arc<Relay>,
    resolver: Resolver,
    router: RouterHandle,
    sessions: Arc<Sessions>,
    store: Arc<Store>,
    up: FakeUpstream,
    usage: Arc<UsageService>,
    vault: Arc<PairingVault>,
}

/// The app with the observation stack behind it, for the tests that write rows into the ledger and then read
/// them back through the analytics, request-log, and dashboard routes.
pub struct Full {
    pub app: Router,
    /// The reader `GET /admin/attention` answers from, spawned on the harness bus; a test feeds it a request's
    /// events through `observe`.
    pub attention: Arc<Attention>,
    /// Held so the reader's bus arm lives as long as the test does.
    pub attention_handles: AttentionHandles,
    pub bus: Bus,
    pub clock_cell: Arc<AtomicI64>,
    pub db: Arc<LedgerDb>,
    /// The secret of the key `desktop` where a case's harness created that key through `created_key_secret`, for the
    /// reports the case sends as the mod. `None` from every builder of this module.
    pub desktop_secret: Option<String>,
    pub keepalive: Arc<Engine>,
    pub ledger: Ledger,
    pub pricing: Arc<Pricing>,
    /// The relay backing the harness's own keepalive engine, exposed so a test can drive a real request
    /// through the proxy listener's own authenticate-and-touch path rather than reaching around it.
    pub relay: Arc<Relay>,
    pub resolver: Resolver,
    pub router: RouterHandle,
    pub store: Arc<Store>,
    pub up: FakeUpstream,
    /// No scheduler runs in the harness, so a test that needs a polled snapshot reads it through `usage.poll`.
    pub usage: Arc<UsageService>,
}

pub async fn admin_parts_full() -> Full {
    full_from(app_with(None, ACCOUNT_UUID, false, None).await)
}

/// `admin_parts_full` with the engine under `caps` in the place of the default session caps.
pub async fn admin_parts_full_with_session_caps(caps: SessionCaps) -> Full {
    full_from(
        build_app_bounded(
            None,
            ACCOUNT_UUID,
            false,
            None,
            None,
            None,
            None,
            None,
            RouterConfig::default(),
            LedgerConfig::default(),
            Duration::from_secs(86_400),
            Duration::from_secs(3_600),
            None,
            None,
            false,
            caps,
        )
        .await,
    )
}

/// The full harness over a ledger on a file under the directory it answers, whose pool of `READERS` connections a
/// test holds one by one. The directory comes back beside the parts so the file outlives the test's last read.
pub async fn admin_parts_full_on_disk() -> (tempfile::TempDir, Full) {
    let dir = tempfile::tempdir().unwrap();
    let parts = build_app_bounded(
        None,
        ACCOUNT_UUID,
        false,
        None,
        None,
        None,
        None,
        None,
        RouterConfig::default(),
        LedgerConfig::default(),
        Duration::from_secs(86_400),
        Duration::from_secs(3_600),
        Some(dir.path().join("ledger.sqlite")),
        None,
        false,
        SessionCaps::default(),
    )
    .await;
    (dir, full_from(parts))
}

/// The full harness with its relay's admission reading the ledger's standing through `accounting`, as the router
/// wires it: a case that needs the router's own `503 ledger_behind` names a reading it can flip.
pub async fn admin_parts_full_with_accounting(accounting: AccountingSource) -> Full {
    full_from(
        build_app(
            None,
            ACCOUNT_UUID,
            false,
            None,
            Some(accounting),
            None,
            None,
            None,
        )
        .await,
    )
}

/// The full harness over a store the caller already holds. The router task reads the routing state once, at
/// spawn, so a test that needs a pin in the list has to write it before this call.
pub async fn admin_parts_full_on(store: Arc<Store>, clock_cell: Arc<AtomicI64>) -> Full {
    full_from(app_with(None, ACCOUNT_UUID, false, Some((store, clock_cell))).await)
}

/// The full harness over a store the caller holds, its ledger's event mirror ticking every `event_poll` rather than
/// the default's 5 s, so a wait for the mirror's copy of a registry write costs a tick of that length. The same
/// interval paces the writer's revision poll, which lands pending budget rows, and the retry of a failed spend read on
/// the ledger's clock, so a budget row a seed provokes lands on that cadence as well. Its router prices a pin's rewrite
/// through the shipped cost model, as `admin_parts_full_on_equivalent` wires it, and its pricer answers `factor` for
/// the Fable week through `SharePricer::with_week_factor`, where the default pricer answers none.
pub async fn admin_parts_full_on_polled(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    event_poll: Duration,
    factor: f64,
) -> Full {
    full_on_equivalent(
        store,
        clock_cell,
        PlanTables::shipped(),
        LedgerConfig {
            event_poll,
            ..LedgerConfig::default()
        },
        Some(factor),
        None,
    )
    .await
}

/// `admin_parts_full_on_polled` with its router's pricer also pricing a pin's burn per window through `rate`, the
/// closure `SharePricer::with_rate` takes, where that harness's pricer prices no burn: the capture prices the pins its
/// rate names, so a round can mark one and the slow-down can slow its account, and every other pin stays unpriced.
pub async fn admin_parts_full_on_polled_rated(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    event_poll: Duration,
    factor: f64,
    rate: impl Fn(&str, Option<&str>, &str, &str, &PinBurn, i64) -> Option<f64> + Send + Sync + 'static,
) -> Full {
    full_on_equivalent(
        store,
        clock_cell,
        PlanTables::shipped(),
        LedgerConfig {
            event_poll,
            ..LedgerConfig::default()
        },
        Some(factor),
        Some(Box::new(rate)),
    )
    .await
}

/// The full harness over a store the caller holds, reading the cost model `costs` and its ledger on `ledger_config`,
/// with its router pricing a pin's rewrite as the Pro share of a window through `costs`, as the router's start wires
/// `SharePricer::with_equivalent`, where the default pricer prices nothing: a case reads a move's cost worked from its
/// own cost model. The settings answer carries the feature listener over the committed certificate, which the
/// capture's fixture alone reads.
pub async fn admin_parts_full_on_equivalent(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    costs: PlanTables,
    ledger_config: LedgerConfig,
) -> Full {
    full_on_equivalent(store, clock_cell, costs, ledger_config, None, None).await
}

/// `admin_parts_full_on_equivalent` with its router's pricer also answering `factor` for the Fable week through
/// `SharePricer::with_week_factor`, so a case reads a move's cost beside a Fable reservation from its own inputs.
pub async fn admin_parts_full_on_equivalent_with_week_factor(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    costs: PlanTables,
    factor: f64,
) -> Full {
    full_on_equivalent(
        store,
        clock_cell,
        costs,
        LedgerConfig::default(),
        Some(factor),
        None,
    )
    .await
}

/// The closure `SharePricer::with_rate` takes, boxed for the one build below.
type BurnRate = dyn Fn(&str, Option<&str>, &str, &str, &PinBurn, i64) -> Option<f64> + Send + Sync;

/// The one build of `admin_parts_full_on_equivalent`, `admin_parts_full_on_polled` and
/// `admin_parts_full_on_polled_rated`. Its pricer wires the equivalent and the regimes of the revision in force at each
/// call from `costs`, as the router's start wires `SharePricer::with_equivalent` and `SharePricer::with_regimes`,
/// answers `factor` for the Fable week where one is given and prices a pin's burn through `rate` where one is given, so
/// the capture's factor and rate leave the equivalent's harness as it is.
async fn full_on_equivalent(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    costs: PlanTables,
    ledger_config: LedgerConfig,
    factor: Option<f64>,
    rate: Option<Box<BurnRate>>,
) -> Full {
    let tables = costs.clone();
    let regime_tables = costs.clone();
    let share = SharePricer::default()
        .with_equivalent(move |window, entrypoint, model, usage, at| {
            tables.equivalent_at(window, entrypoint, model, usage, at, at, at)
        })
        .with_regimes(move |at| {
            let rates = regime_tables.regime_rates(phoebis_routing::FIVE_HOUR, at);
            let mut regimes: Vec<(String, Vec<String>)> = rates
                .regimes
                .into_keys()
                .map(|name| {
                    let mut entrypoints: Vec<String> = rates
                        .entrypoints
                        .iter()
                        .filter(|(_, regime)| **regime == name)
                        .map(|(entrypoint, _)| entrypoint.clone())
                        .collect();
                    entrypoints.sort();
                    (name, entrypoints)
                })
                .collect();
            regimes.sort();
            regimes
        });
    let share = match factor {
        Some(factor) => share.with_week_factor(move |window, _| {
            (window == phoebis_routing::SEVEN_DAY_FABLE).then_some(factor)
        }),
        None => share,
    };
    let share = match rate {
        Some(rate) => share.with_rate(rate),
        None => share,
    };
    full_from(
        build_app_bounded(
            None,
            ACCOUNT_UUID,
            false,
            Some((store, clock_cell)),
            None,
            None,
            None,
            Some(costs),
            RouterConfig {
                share,
                ..RouterConfig::default()
            },
            ledger_config,
            Duration::from_secs(86_400),
            Duration::from_secs(3_600),
            None,
            None,
            true,
            SessionCaps::default(),
        )
        .await,
    )
}

/// The full harness pricing dollars through `prices` rather than the shipped table, over a fresh store.
pub async fn admin_parts_full_priced(prices: PriceRevisions) -> Full {
    full_from(
        build_app(
            None,
            ACCOUNT_UUID,
            false,
            None,
            None,
            Some(prices),
            None,
            None,
        )
        .await,
    )
}

/// The full harness over a store the caller holds, its router pricing a pin's burn per window through `rate`, the
/// closure `SharePricer::with_rate` takes, where the default pricer prices nothing: a case reads a projection, a
/// runway and a spare rate of its own rates rather than the shipped cost model's.
pub async fn admin_parts_full_on_rated(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    rate: impl Fn(&str, Option<&str>, &str, &str, &PinBurn, i64) -> Option<f64> + Send + Sync + 'static,
) -> Full {
    full_from(
        build_app_routed(
            None,
            ACCOUNT_UUID,
            false,
            Some((store, clock_cell)),
            None,
            None,
            None,
            None,
            RouterConfig {
                share: SharePricer::default().with_rate(rate),
                ..RouterConfig::default()
            },
            LedgerConfig::default(),
        )
        .await,
    )
}

/// The full harness over a store the caller holds, its router's pricer answering `factor` for the Fable week through
/// `SharePricer::with_week_factor`, the builder the router's start wires the cost model's factor through, where the
/// default pricer answers none: a case reads a Fable reservation worked from its own factor.
pub async fn admin_parts_full_on_week_factor(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    factor: f64,
) -> Full {
    full_from(
        build_app_routed(
            None,
            ACCOUNT_UUID,
            false,
            Some((store, clock_cell)),
            None,
            None,
            None,
            None,
            RouterConfig {
                share: SharePricer::default().with_week_factor(move |window, _| {
                    (window == phoebis_routing::SEVEN_DAY_FABLE).then_some(factor)
                }),
                ..RouterConfig::default()
            },
            LedgerConfig::default(),
        )
        .await,
    )
}

/// The full harness with its ledger on `ledger_config`, whose two day counts the settings route mirrors: a case that
/// sets them apart tells each member from the other, which the default's two equal figures cannot.
pub async fn admin_parts_full_retained(ledger_config: LedgerConfig) -> Full {
    full_from(
        build_app_routed(
            None,
            ACCOUNT_UUID,
            false,
            None,
            None,
            None,
            None,
            None,
            RouterConfig::default(),
            ledger_config,
        )
        .await,
    )
}

/// `admin_parts_full_retained` with the cost model `costs` in place of the shipped one, so a case holds an entry dated
/// ahead of the harness's clock.
pub async fn admin_parts_full_retained_costed(
    ledger_config: LedgerConfig,
    costs: PlanTables,
) -> Full {
    full_from(
        build_app_routed(
            None,
            ACCOUNT_UUID,
            false,
            None,
            None,
            None,
            None,
            Some(costs),
            RouterConfig::default(),
            ledger_config,
        )
        .await,
    )
}

/// The full harness reading the subscription cost model `costs` rather than the shipped one, over a fresh store, so a
/// case names a model the list leaves unweighted without reading the shipped file.
pub async fn admin_parts_full_costed(costs: PlanTables) -> Full {
    full_from(
        build_app(
            None,
            ACCOUNT_UUID,
            false,
            None,
            None,
            None,
            None,
            Some(costs),
        )
        .await,
    )
}

/// The same over a store the caller holds (the router task loads its pins at spawn, so a pin is written first).
pub async fn admin_parts_full_on_costed(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    costs: PlanTables,
) -> Full {
    full_from(
        build_app(
            None,
            ACCOUNT_UUID,
            false,
            Some((store, clock_cell)),
            None,
            None,
            None,
            Some(costs),
        )
        .await,
    )
}

/// The same over a store the caller holds (the router task loads its pins at spawn, so a pin is written first).
pub async fn admin_parts_full_on_priced(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    prices: PriceRevisions,
) -> Full {
    full_from(
        build_app(
            None,
            ACCOUNT_UUID,
            false,
            Some((store, clock_cell)),
            None,
            Some(prices),
            None,
            None,
        )
        .await,
    )
}

/// The full harness pricing dollars and shares through the ledger's test tables rather than the shipped files, over
/// `store` where the caller holds one, so a case works both its dollars and its shares out by hand from the fixtures.
pub async fn admin_parts_full_test_tables(store: Option<(Arc<Store>, Arc<AtomicI64>)>) -> Full {
    full_from(
        build_app(
            None,
            ACCOUNT_UUID,
            false,
            store,
            None,
            Some(phoebis_ledger::test_tables::api_prices()),
            None,
            Some(phoebis_ledger::test_tables::subscription_costs()),
        )
        .await,
    )
}

/// The full harness over a store the caller holds, its sessions route bounded by `session_expiry` and
/// `non_companion_idle` rather than the defaults' 24 hours and one hour.
pub async fn admin_parts_full_on_bounded(
    store: Arc<Store>,
    clock_cell: Arc<AtomicI64>,
    session_expiry: Duration,
    non_companion_idle: Duration,
) -> Full {
    full_from(
        build_app_bounded(
            None,
            ACCOUNT_UUID,
            false,
            Some((store, clock_cell)),
            None,
            None,
            None,
            None,
            RouterConfig::default(),
            LedgerConfig::default(),
            session_expiry,
            non_companion_idle,
            None,
            None,
            false,
            SessionCaps::default(),
        )
        .await,
    )
}

/// The full harness with the attention reader asking `pairs` for the router's loaded listener pairs, which it does on
/// its blocking worker, so a case can end that worker without an answer.
pub async fn admin_parts_full_with_pairs(pairs: Arc<dyn TlsPairs>) -> Full {
    full_from(
        build_app_bounded(
            None,
            ACCOUNT_UUID,
            false,
            None,
            None,
            None,
            None,
            None,
            RouterConfig::default(),
            LedgerConfig::default(),
            Duration::from_secs(86_400),
            Duration::from_secs(3_600),
            None,
            Some(pairs),
            false,
            SessionCaps::default(),
        )
        .await,
    )
}

fn full_from(parts: Parts) -> Full {
    Full {
        app: parts.app,
        attention: parts.attention,
        attention_handles: parts.attention_handles,
        bus: parts.bus,
        clock_cell: parts.clock_cell,
        db: parts.db,
        desktop_secret: None,
        keepalive: parts.keepalive,
        ledger: parts.ledger,
        pricing: parts.pricing,
        relay: parts.relay,
        resolver: parts.resolver,
        router: parts.router,
        store: parts.store,
        up: parts.up,
        usage: parts.usage,
    }
}

/// Writes `rows` into the ledger's `routing_conditions` as its hourly fold would, once the fold the ledger runs at
/// start has finished, so that one never lands over them.
pub async fn seed_conditions(parts: &Full, rows: &[phoebis_ledger::RoutingCondition]) {
    let stats = parts.ledger.stats();
    wait_for(Duration::from_secs(5), || {
        (stats.condition_folds.load(Ordering::SeqCst) >= 1).then_some(())
    })
    .await;
    parts
        .db
        .write(|c| {
            for row in rows {
                c.execute(
                    "INSERT INTO routing_conditions (kind, subject_kind, subject_id, pool_id, since, count, \
                     detail_json, computed_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![
                        row.kind.as_str(),
                        row.subject_kind,
                        row.subject_id,
                        row.pool_id,
                        row.since,
                        row.count as i64,
                        row.detail.to_string(),
                        row.computed_at
                    ],
                )?;
            }
            Ok(())
        })
        .unwrap();
}

/// Parks one priced record of `pool` on `account` at `at`. Its record is not JSON, so the ledger's start pass, which
/// lands every parked row whose record parses, never takes it out from under the read.
pub fn park_unreadable(db: &LedgerDb, pool: &str, account: &str, at: i64) {
    db.write(|c| {
        c.execute_batch(&format!(
            "INSERT INTO parked_records (parked_at, last_tried_at, request_id, pool_id, account_id, record, error) \
             VALUES ({at}, {at}, 'parked-{at}', '{pool}', '{account}', 'not json', 'refused by test');"
        ))?;
        Ok(())
    })
    .unwrap();
}

/// Steps the harness clock, which the ledger's waits read.
pub fn step(parts: &Full, by: Duration) {
    parts
        .clock_cell
        .fetch_add(by.as_millis() as i64, Ordering::SeqCst);
}

/// The writer's retrying count.
pub fn retrying(parts: &Full) -> u64 {
    parts.ledger.stats().retrying.load(Ordering::SeqCst)
}

/// A step past the replay route's bound, so a replay asked for while the writer holds a batch is refused.
pub fn step_past_replay_bound(parts: &Full) {
    step(parts, Duration::from_secs(31));
}

/// Records `request` widened to a 512 KiB row on a filled disk, so the writer holds its batch under retry and takes
/// no turn between batches until the disk is freed.
pub async fn hold_the_writer(parts: &Full, request: RequestRecord, attempts: Vec<AttemptRecord>) {
    parts.db.fill_the_disk();
    parts
        .ledger
        .record_request(Record::Request {
            request: RequestRecord {
                user_agent: Some("x".repeat(512 << 10)),
                ..request
            },
            attempts,
            bodies: None,
        })
        .await;
    wait_for(Duration::from_secs(5), || {
        (retrying(parts) == 1).then_some(())
    })
    .await;
}

/// Frees the disk and steps the clock a hold at a time until the held batch lands: the writer waits on an in-place
/// retry or on its hold, and reads the clock every 250 ms, so each step gets a second to be seen.
pub async fn free_the_writer(parts: &Full) {
    parts.db.free_the_disk();
    for _ in 0..10 {
        step(parts, BATCH_RETRY_HOLD);
        let until = std::time::Instant::now() + Duration::from_secs(1);
        while std::time::Instant::now() < until {
            if retrying(parts) == 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    panic!("the held batch never landed");
}

/// The generation the store stamped for `key_id`. A companion session belongs to the key and the generation
/// that registered it, so every engine call names the pair.
pub fn generation(store: &Store, key_id: &str) -> i64 {
    store.api_key(key_id).unwrap().unwrap().created_at
}

/// Creates a router key through `POST /admin/keys` with the case's own body and answers the secret of the 201 answer,
/// which the route shows this once.
pub async fn created_key_secret(app: &Router, cookie: &str, body: &str) -> String {
    let created = post(app, "/admin/keys", body, Some(cookie)).await;
    assert_eq!(created.status(), StatusCode::CREATED, "the key is created");
    json(created).await["secret"]
        .as_str()
        .expect("a created key answers its secret once")
        .to_string()
}

/// Posts one report to the events route under the bearer `secret` and answers the acknowledgment's body.
///
/// The report goes as the mod sends it: under the request generation the body carries, which the caller takes from
/// the agent's last answer, and once more under the generation that a `stale_request_generation` refusal names, under
/// the same sequence, which the refusal did not take. The generation of an agent's reports moves at a release, at the
/// restart of a released agent, at a report of the state `unknown` and at the session's end, so a report sent across
/// such an event meets the refusal. `body` is a JSON object, and `protocol` is filled with 1 where the body names none,
/// and on a `session_start` `cache_warming` with `true` and `reported_facts` with the three kinds, each where the body
/// names none.
pub async fn report_as_the_mod(
    engine: &Arc<Engine>,
    secret: &str,
    mut body: serde_json::Value,
) -> serde_json::Value {
    let fields = body
        .as_object_mut()
        .expect("a report's body is a JSON object");
    if fields.get("event") == Some(&serde_json::json!("session_start")) {
        fields
            .entry("cache_warming")
            .or_insert(serde_json::Value::Bool(true));
        fields
            .entry("reported_facts")
            .or_insert(serde_json::json!(["agents", "project", "title"]));
    }
    let (mut status, mut answer) = report_answer(engine, secret, &body).await;
    if status == StatusCode::CONFLICT && answer["code"] == "stale_request_generation" {
        body["request_generation"] = answer["request_generation"].clone();
        (status, answer) = report_answer(engine, secret, &body).await;
    }
    assert_eq!(status, StatusCode::OK, "the report is taken: {answer}");
    answer
}

/// One post of `body` to the events route over `engine` under the bearer `secret`, sent once whatever the route
/// answers, for a case that reads a refusal: the answer's status and body. `protocol` is filled with 1 where the body
/// names none.
pub async fn report_answer(
    engine: &Arc<Engine>,
    secret: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let mut body = body.clone();
    body.as_object_mut()
        .expect("a report's body is a JSON object")
        .entry("protocol")
        .or_insert(1.into());
    let request = Request::builder()
        .method("POST")
        .uri(phoebis_session_engine::EVENTS_PATH)
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {secret}"))
        .body(Body::from(serde_json::to_vec(&body).unwrap()))
        .unwrap();
    let answer = phoebis_session_engine::events_router(engine.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = answer.status();
    let bytes = answer.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&bytes).into()));
    (status, body)
}

pub async fn admin_app() -> (Router, FakeUpstream) {
    let parts = app_with(None, ACCOUNT_UUID, false, None).await;
    (parts.app, parts.up)
}

/// The app with `reload` standing in for the router's certificate pairs, so the reload route answers its outcomes.
pub async fn admin_app_reloading(reload: Arc<dyn TlsReload>) -> (Router, FakeUpstream) {
    let parts = build_app(
        None,
        ACCOUNT_UUID,
        false,
        None,
        None,
        None,
        Some(reload),
        None,
    )
    .await;
    (parts.app, parts.up)
}

pub async fn admin_app_paired() -> (Router, FakeUpstream) {
    let parts = app_with(Some(fixture_identity()), ACCOUNT_UUID, false, None).await;
    (parts.app, parts.up)
}

/// A paired slot with its usage service and the router behind it.
pub struct Polled {
    pub app: Router,
    pub claims: Arc<Claims>,
    pub clock_cell: Arc<AtomicI64>,
    pub db: Arc<LedgerDb>,
    pub ledger: Ledger,
    pub router: RouterHandle,
    pub store: Arc<Store>,
    pub up: FakeUpstream,
    pub usage: Arc<UsageService>,
}

/// No scheduler runs here, so the test reads the endpoint through `usage.poll` where a running router's
/// schedule would, and a manual refresh reads it through the poll's path.
pub async fn admin_parts_polled() -> Polled {
    let parts = build_app(
        Some(fixture_identity()),
        ACCOUNT_UUID,
        false,
        None,
        None,
        None,
        None,
        None,
    )
    .await;
    Polled {
        app: parts.app,
        claims: parts.claims,
        clock_cell: parts.clock_cell,
        db: parts.db,
        ledger: parts.ledger,
        router: parts.router,
        store: parts.store,
        up: parts.up,
        usage: parts.usage,
    }
}

/// A paired slot whose upstream now answers as a different account, which is how the re-pairing test
/// presents somebody else's login to a slot that is already bound.
pub async fn admin_app_paired_as(uuid: &str) -> (Router, FakeUpstream) {
    let parts = app_with(Some(fixture_identity()), uuid, false, None).await;
    (parts.app, parts.up)
}

/// A paired slot whose last refresh resolved uncertain, which is the state an operator has to be shown.
pub async fn admin_app_quarantined(detail: &str) -> (Router, FakeUpstream) {
    let (router, up, _, _) = quarantined_parts(detail).await;
    (router, up)
}

/// The unpaired app with the store and the router behind it, for the tests that have to look past the HTTP
/// surface at what a write did to the registry or to the published snapshot.
pub async fn admin_parts() -> (Router, FakeUpstream, Arc<Store>, RouterHandle) {
    let parts = app_with(None, ACCOUNT_UUID, false, None).await;
    (parts.app, parts.up, parts.store, parts.router)
}

/// The unpaired app with the vault behind it, for the tests that have to look at what the vault still
/// holds after a pairing was left unfinished.
pub async fn admin_parts_with_vault() -> (
    Router,
    FakeUpstream,
    Arc<Store>,
    RouterHandle,
    Arc<PairingVault>,
) {
    let parts = app_with(None, ACCOUNT_UUID, false, None).await;
    (parts.app, parts.up, parts.store, parts.router, parts.vault)
}

/// The unpaired app with what the router's sweeper sweeps, and the clock the routes read, for the tests that
/// step time past a pairing's end and sweep as the sweeper would.
pub struct Sweepable {
    pub app: Router,
    pub clock_cell: Arc<AtomicI64>,
    pub pairing: Arc<PairingSessions>,
    pub sessions: Arc<Sessions>,
    pub vault: Arc<PairingVault>,
}

pub async fn admin_parts_sweepable() -> Sweepable {
    let parts = app_with(None, ACCOUNT_UUID, false, None).await;
    Sweepable {
        app: parts.app,
        clock_cell: parts.clock_cell,
        pairing: parts.pairing,
        sessions: parts.sessions,
        vault: parts.vault,
    }
}

/// A second app over a store another `Parts` already opened, so its router task loads whatever the store
/// holds at this moment rather than what it held when the first app started. Its parts read a new cell at `NOW` while
/// the store keeps the clock of its open, so a case that steps the store's clock takes `admin_parts_full_on` with that
/// clock's cell.
pub async fn admin_parts_on(store: Arc<Store>) -> (Router, FakeUpstream, Arc<Store>, RouterHandle) {
    let parts = app_with(
        None,
        ACCOUNT_UUID,
        false,
        Some((store, Arc::new(AtomicI64::new(NOW)))),
    )
    .await;
    (parts.app, parts.up, parts.store, parts.router)
}

/// A paired slot with the store and the manager behind it, for a test that reads what a confirmation did to the
/// bundle the manager hands out.
pub async fn paired_parts() -> (Router, FakeUpstream, Arc<Store>, Arc<CredentialManager>) {
    let parts = app_with(Some(fixture_identity()), ACCOUNT_UUID, false, None).await;
    (parts.app, parts.up, parts.store, parts.manager)
}

/// The same slot with the store and the manager behind it, for the tests that have to look past the HTTP
/// surface at what a confirmation did to the account's bookkeeping.
pub async fn quarantined_parts(
    detail: &str,
) -> (Router, FakeUpstream, Arc<Store>, Arc<CredentialManager>) {
    let parts = app_with(Some(fixture_identity()), ACCOUNT_UUID, false, None).await;
    let attempt = open_attempt(&parts.store, "business");
    parts
        .store
        .resolve_refresh_attempt(
            attempt,
            1,
            AttemptOutcome::Uncertain {
                cause: "refresh_response_lost".into(),
                detail: detail.to_string(),
            },
        )
        .unwrap();
    (parts.app, parts.up, parts.store, parts.manager)
}

/// Opens the account's refresh attempt through the store's one read, as the refresh job does, and answers its id.
pub fn open_attempt(store: &Store, account_id: &str) -> u64 {
    let read = store.read_for_refresh(account_id, |_| true, |_, _| true);
    match read
        .expect("the store reads the account")
        .map(|read| read.attempt)
    {
        Some(RefreshAttempt::Opened(id)) => id,
        _ => panic!("no refresh attempt opened for {account_id}"),
    }
}

/// A paired slot with an already-expired token, backing off after the token endpoint rejected the last
/// refresh: the state an operator has to be shown even though no refresh attempt is left open.
pub async fn backing_off_parts() -> (
    Router,
    FakeUpstream,
    Arc<Store>,
    Arc<CredentialManager>,
    Arc<AtomicI64>,
) {
    let parts = app_with(Some(fixture_identity()), ACCOUNT_UUID, false, None).await;
    parts
        .store
        .commit_credentials(
            "business",
            1,
            1,
            Some(1),
            None,
            &NewBundle {
                access_token: Secret::new("sk-ant-oat01-PLACEHOLDER"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: NOW - 3_600_000,
                expires_at: NOW - 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    parts.up.set_rule_after(
        0,
        "/v1/oauth/token",
        Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    );
    let _ = parts.manager.acquire("business").await;
    let _ = parts.manager.acquire("business").await;
    (
        parts.app,
        parts.up,
        parts.store,
        parts.manager,
        parts.clock_cell,
    )
}

/// Switches the token endpoint back to a successful, identity-matched response, for a test that drives a
/// refresh past a rejection it set up earlier.
pub fn succeed_token_requests(up: &FakeUpstream) {
    up.set_rule_after(
        0,
        "/v1/oauth/token",
        Respond::Json {
            status: 200,
            headers: vec![],
            body: as_account(control_response(ControlFixture::Token), ACCOUNT_UUID),
        },
    );
}

/// The app with `tls` set, for the cookie's flag and the `https://` a presented `Origin` then needs; every other
/// builder runs plain.
pub async fn admin_app_tls() -> (Router, FakeUpstream) {
    let parts = app_with(None, ACCOUNT_UUID, true, None).await;
    (parts.app, parts.up)
}

pub async fn get(app: &Router, path: &str, cookie: Option<&str>) -> Response<Body> {
    send(app, "GET", path, "", cookie, None).await
}

pub async fn post(app: &Router, path: &str, body: &str, cookie: Option<&str>) -> Response<Body> {
    send(app, "POST", path, body, cookie, None).await
}

/// A POST carrying the `Origin` header a browser attaches to every cross-site write.
pub async fn post_from(
    app: &Router,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    origin: &str,
) -> Response<Body> {
    send(app, "POST", path, body, cookie, Some(origin)).await
}

/// A login or mutation carrying `X-Forwarded-Proto` as a front would set it.
pub async fn post_forwarded(
    app: &Router,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    proto: &str,
) -> Response<Body> {
    send_ex(
        app,
        "POST",
        path,
        body,
        cookie,
        None,
        None,
        Some("application/json"),
        Some(proto),
    )
    .await
}

pub async fn delete(app: &Router, path: &str, cookie: Option<&str>) -> Response<Body> {
    send(app, "DELETE", path, "", cookie, None).await
}

pub async fn patch(app: &Router, path: &str, body: &str, cookie: Option<&str>) -> Response<Body> {
    send(app, "PATCH", path, body, cookie, None).await
}

pub async fn put(app: &Router, path: &str, body: &str, cookie: Option<&str>) -> Response<Body> {
    send(app, "PUT", path, body, cookie, None).await
}

pub async fn json(response: Response<Body>) -> serde_json::Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

/// Polls a GET until `ready` accepts its JSON, within five seconds: the ledger task lands a write a batch
/// after the record was offered, so a view read straight after a `record` may be one batch behind.
pub async fn wait_json(
    app: &Router,
    path: &str,
    cookie: &str,
    ready: impl Fn(&serde_json::Value) -> bool,
) -> serde_json::Value {
    let give_up = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let value = json(get(app, path, Some(cookie)).await).await;
        if ready(&value) {
            return value;
        }
        assert!(
            tokio::time::Instant::now() < give_up,
            "{path} never became ready: {value}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Waits until the writer has committed the request `id`, read off the ledger rather than a route: `record` queues a
/// row and lands it a batch later, and a route poll that reads first caches the older part of its lifetime without
/// the row for the hour, so a test lands its historical rows through this before its first poll.
pub async fn landed(parts: &Full, id: &str) {
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request(id).await.unwrap()
    })
    .await;
}

pub fn cookie_of(response: &Response<Body>) -> String {
    response
        .headers()
        .get("set-cookie")
        .expect("a login response carries the session cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .strip_prefix("phoebis_admin=")
        .expect("the cookie is named phoebis_admin")
        .to_string()
}

pub async fn login(app: &Router, secret: &str) -> String {
    let response = post(
        app,
        "/admin/session",
        &format!(r#"{{"secret":"{secret}"}}"#),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    cookie_of(&response)
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
) -> Response<Body> {
    send_ex(
        app,
        method,
        path,
        body,
        cookie,
        origin,
        None,
        Some("application/json"),
        None,
    )
    .await
}

/// A request naming its own `Origin` and `Host`, for the same-authority check that compares one against the
/// other rather than against a configured value.
pub async fn send_with_host(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    origin: &str,
    host: &str,
) -> Response<Body> {
    send_ex(
        app,
        method,
        path,
        body,
        cookie,
        Some(origin),
        Some(host),
        Some("application/json"),
        None,
    )
    .await
}

/// A request naming its own `Origin` and `Host` behind a front, with `X-Forwarded-Proto` as the front sets it.
#[allow(clippy::too_many_arguments)]
pub async fn send_fronted(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    origin: &str,
    host: &str,
    proto: &str,
) -> Response<Body> {
    send_ex(
        app,
        method,
        path,
        body,
        cookie,
        Some(origin),
        Some(host),
        Some("application/json"),
        Some(proto),
    )
    .await
}

/// A request whose `Content-Type` is the given value, or none at all.
pub async fn send_typed(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    content_type: Option<&str>,
) -> Response<Body> {
    send_ex(
        app,
        method,
        path,
        body,
        cookie,
        None,
        None,
        content_type,
        None,
    )
    .await
}

// A real request's `Content-Length` reflects what a client actually sent; a non-empty body here carries the
// same header so the gate's `carries_body` check sees what a browser's would.
#[allow(clippy::too_many_arguments)]
async fn send_ex(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    cookie: Option<&str>,
    origin: Option<&str>,
    host: Option<&str>,
    content_type: Option<&str>,
    forwarded_proto: Option<&str>,
) -> Response<Body> {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(content_type) = content_type {
        request = request.header("content-type", content_type);
    }
    if !body.is_empty() {
        request = request.header("content-length", body.len().to_string());
    }
    if let Some(cookie) = cookie {
        request = request.header("cookie", format!("phoebis_admin={cookie}"));
    }
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    if let Some(host) = host {
        request = request.header("host", host);
    }
    if let Some(proto) = forwarded_proto {
        request = request.header("x-forwarded-proto", proto);
    }
    app.clone()
        .oneshot(request.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap()
}

fn fixture_identity() -> Identity {
    Identity {
        account_uuid: ACCOUNT_UUID.into(),
        email: "test@example.invalid".into(),
        organization_uuid: Some("00000000-0000-4000-8000-000000000002".into()),
    }
}

async fn app_with(
    identity: Option<Identity>,
    upstream_uuid: &str,
    tls: bool,
    store: Option<(Arc<Store>, Arc<AtomicI64>)>,
) -> Parts {
    build_app(identity, upstream_uuid, tls, store, None, None, None, None).await
}

#[allow(clippy::too_many_arguments)]
async fn build_app(
    identity: Option<Identity>,
    upstream_uuid: &str,
    tls: bool,
    store: Option<(Arc<Store>, Arc<AtomicI64>)>,
    accounting: Option<AccountingSource>,
    prices: Option<PriceRevisions>,
    tls_reload: Option<Arc<dyn TlsReload>>,
    costs: Option<PlanTables>,
) -> Parts {
    build_app_routed(
        identity,
        upstream_uuid,
        tls,
        store,
        accounting,
        prices,
        tls_reload,
        costs,
        RouterConfig::default(),
        LedgerConfig::default(),
    )
    .await
}

/// `build_app` with the router spawned on `routing` and the ledger on `ledger_config`, whose two day counts the
/// settings view mirrors.
#[allow(clippy::too_many_arguments)]
async fn build_app_routed(
    identity: Option<Identity>,
    upstream_uuid: &str,
    tls: bool,
    store: Option<(Arc<Store>, Arc<AtomicI64>)>,
    accounting: Option<AccountingSource>,
    prices: Option<PriceRevisions>,
    tls_reload: Option<Arc<dyn TlsReload>>,
    costs: Option<PlanTables>,
    routing: RouterConfig,
    ledger_config: LedgerConfig,
) -> Parts {
    build_app_bounded(
        identity,
        upstream_uuid,
        tls,
        store,
        accounting,
        prices,
        tls_reload,
        costs,
        routing,
        ledger_config,
        Duration::from_secs(86_400),
        Duration::from_secs(3_600),
        None,
        None,
        false,
        SessionCaps::default(),
    )
    .await
}

/// The harness's two accounts on `store`: `business`, an OAuth slot paired as `identity` where one is given and
/// unpaired otherwise, and `direct`, an API-key slot. A routing row lands only for an account the store holds, and the
/// router reads those rows once, at its start, so a caller that writes one ahead of the harness seeds the accounts here
/// first, and the builder then seeds none.
pub fn seed_accounts(store: &Store, identity: Option<Identity>) {
    let paired = identity.is_some();
    store
        .insert_account(&AccountRow {
            label: "Business".into(),
            identity,
            state: if paired {
                AccountState::Ready
            } else {
                AccountState::Unpaired
            },
            ..AccountRow::for_tests("business", AccountKind::Oauth)
        })
        .unwrap();
    if paired {
        // Far from expiry, so reading usage never triggers a refresh of its own against the fake.
        store
            .commit_credentials(
                "business",
                1,
                1,
                None,
                None,
                &NewBundle {
                    access_token: Secret::new("sk-ant-oat01-PLACEHOLDER"),
                    refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                    issued_at: NOW,
                    expires_at: NOW + 3_600_000,
                    refresh_expires_at: None,
                    scopes: "user:profile user:inference".into(),
                },
            )
            .unwrap();
    }

    // Every app carries an API-key slot as well, since verification is the one route that only an
    // API-key account reaches.
    store
        .insert_account(&AccountRow {
            label: "Direct".into(),
            ..AccountRow::for_tests("direct", AccountKind::ApiKey)
        })
        .unwrap();
    store
        .set_api_key_secret("direct", &Secret::new(API_KEY))
        .unwrap();
}

/// `build_app_routed` with the sessions route bounded by `session_expiry` and `non_companion_idle`, which the settings
/// view mirrors, and the ledger on the file at `ledger_path` where one is given, on a file under a temporary directory
/// otherwise. `features` gives the settings answer a feature listener, which a router without the `features` block
/// answers as null, and the engine holds its sessions under `session_caps`.
#[allow(clippy::too_many_arguments)]
async fn build_app_bounded(
    identity: Option<Identity>,
    upstream_uuid: &str,
    tls: bool,
    store: Option<(Arc<Store>, Arc<AtomicI64>)>,
    accounting: Option<AccountingSource>,
    prices: Option<PriceRevisions>,
    tls_reload: Option<Arc<dyn TlsReload>>,
    costs: Option<PlanTables>,
    routing: RouterConfig,
    ledger_config: LedgerConfig,
    session_expiry: Duration,
    non_companion_idle: Duration,
    ledger_path: Option<PathBuf>,
    pairs: Option<Arc<dyn TlsPairs>>,
    features: bool,
    session_caps: SessionCaps,
) -> Parts {
    let up = fake_control_plane(upstream_uuid).await;
    let p = claude_code_2_1_310_linux_x64();
    let (store, clock_cell) = store.unwrap_or_else(|| {
        let clock_cell = Arc::new(AtomicI64::new(NOW));
        let store = Store::open_in_memory(&StorageKey::generate(), clock_of(&clock_cell)).unwrap();
        (Arc::new(store), clock_cell)
    });
    let clock = clock_of(&clock_cell);
    // A store handed in by the caller already carries its own accounts; seeding it again would collide.
    if store.accounts().unwrap().is_empty() {
        seed_accounts(&store, identity);
    }

    let addr = up.addr();
    // An authority with an explicit port names another loopback fake on that port; everything else is `up`.
    let resolver: Resolver = Arc::new(move |authority: &str| {
        let resolved = authority
            .rsplit_once(':')
            .and_then(|(_, port)| port.parse::<u16>().ok())
            .map(|port| std::net::SocketAddr::from(([127, 0, 0, 1], port)))
            .or(Some(addr));
        Box::pin(async move { resolved }) as ResolveFuture
    });
    let mut control_builder = connector_builder(p, Plane::Control).unwrap();
    trust_extra_ca(&mut control_builder, up.ca_pem()).unwrap();
    let control = Arc::new(ControlClient::new(
        p,
        control_builder.build(),
        resolver.clone(),
    ));
    let manager = Arc::new(CredentialManager::new(
        store.clone(),
        control.clone(),
        p,
        clock.clone(),
    ));
    let usage = Arc::new(UsageService::new(
        manager.clone(),
        control.clone(),
        p,
        4,
        clock.clone(),
        clock.clone(),
    ));
    let mut inference_builder = connector_builder(p, Plane::Inference).unwrap();
    trust_extra_ca(&mut inference_builder, up.ca_pem()).unwrap();
    let pool = Arc::new(Pool::new(
        inference_builder.build(),
        4,
        Duration::from_secs(60),
    ));
    let router_handle = spawn(store.clone(), clock.clone(), routing).unwrap();
    let catalog = Arc::new(CatalogService::new(
        store.clone(),
        manager.clone(),
        pool.clone(),
        resolver.clone(),
        router_handle.clone(),
        clock.clone(),
        DISCOVERY_TIMEOUT,
        Duration::from_secs(5),
    ));
    let bus = Bus::new();
    let db = Arc::new(match ledger_path {
        Some(path) => LedgerDb::open(&path).unwrap(),
        None => {
            let dir = tempfile::tempdir().unwrap();
            let db = LedgerDb::open(&dir.path().join("ledger.sqlite")).unwrap();
            // The ledger's own tasks hold the file until the runtime ends, while most helpers answer a few of the
            // parts and drop the rest, so a task of the same runtime holds the directory as long.
            tokio::spawn(async move {
                let _dir = dir;
                std::future::pending::<()>().await
            });
            db
        }
    });
    let pricing = Arc::new(Pricing::new(prices.unwrap_or_else(PriceRevisions::shipped)));
    let metrics = Arc::new(Metrics::new());
    let tables = Arc::new(costs.unwrap_or_else(PlanTables::shipped));
    let ledger = spawn_ledger(
        db.clone(),
        pricing.clone(),
        tables.clone(),
        store.clone(),
        &bus,
        router_handle.clone(),
        clock.clone(),
        metrics.clone(),
        ledger_config.clone(),
    );
    // The admin harness had no relay before this task; keepalive needs one to probe through, even though
    // nothing here drives its scheduler.
    let limits = Limits {
        body_budget_bytes: 512 << 20,
        body_capture_max_hours: BODY_CAPTURE_MAX_HOURS,
        body_read_timeout: Duration::from_secs(60),
        connect_timeout: Duration::from_secs(10),
        cooldown_fallback: Duration::from_secs(60),
        domain_check_timeout: Duration::from_secs(30),
        domain_checks_per_source: 4,
        domain_checks_total: 16,
        head_timeout: Duration::from_secs(10),
        hold_timeout: Duration::from_secs(30),
        idle_timeout: Duration::from_secs(600),
        key_body_reads: 128,
        key_sockets: 256,
        max_request_bytes: 32 << 20,
        model_rejection: Duration::from_secs(3_600),
        socket_check_interval: Duration::from_secs(30),
        socket_idle_timeout: Duration::from_secs(90),
        sockets_total: 2_048,
        upstream_gzip: UpstreamGzip::Auto,
    };
    let relay = Relay::new(
        store.clone(),
        manager.clone(),
        pool,
        router_handle.clone(),
        resolver.clone(),
        clock.clone(),
        limits,
        catalog.clone(),
    )
    .with_bus(bus.clone());
    let relay = Arc::new(match accounting {
        Some(source) => relay.with_accounting(source),
        None => relay,
    });
    let keepalive = Engine::new(EngineParts {
        bus: bus.clone(),
        clock: clock.clone(),
        ledger: ledger.clone(),
        limits: KeepaliveLimits::default(),
        max_request_bytes: 32 << 20,
        metrics: metrics.clone(),
        pricing: pricing.clone(),
        relay: relay.clone(),
        router: router_handle.clone(),
        session_caps,
        session_expiry: Duration::from_secs(86_400),
        store: store.clone(),
        tables: tables.clone(),
        // No jitter, so a probe's due instant reads the same in every capture.
        timing: KeepaliveTiming {
            jitter_5m_ms: 0,
            jitter_1h_ms: 0,
            ..KeepaliveTiming::default()
        },
    });
    let (attention, attention_handles) = phoebis_attention::spawn(AttentionParts {
        bus: bus.clone(),
        clock: clock.clone(),
        feature_ca: None,
        keepalive: Arc::new(EngineFacts {
            engine: keepalive.clone(),
        }),
        ledger: Some(ledger.clone()),
        limit_reset_warning_days: 5,
        router: router_handle.clone(),
        store: store.clone(),
        tls: pairs,
        usage: Some(usage.clone()),
    });
    let settings = Arc::new(SettingsView {
        api_prices_path: None,
        features: features.then(|| FeaturesView {
            // Made with the committed file: `sha256sum tests/fixtures/feature-ca.pem` and the certificate's end,
            // `date -d "$(openssl x509 -noout -enddate -in tests/fixtures/feature-ca.pem | cut -d= -f2)" +%s000`.
            ca_expires: 2_106_432_000_000,
            ca_fingerprint: "70a9e2bcbca574e633d412ec31bdfd221c61147a8379c66a043c33bc2b44feee"
                .into(),
            ca_pem: include_str!("../fixtures/feature-ca.pem").into(),
            listen: "127.0.0.1:8443".into(),
        }),
        ledger_path: "test".into(),
        limit_reset_warning_days: 5,
        metrics_listen: "127.0.0.1:9464".into(),
        proxy_listen: "test".into(),
        proxy_tls: tls,
        retention_days: ledger_config.retention_days,
        rollup_retention_days: ledger_config.rollup_retention_days,
        storage_path: "test".into(),
        subscription_costs_path: None,
    });
    let vault = Arc::new(PairingVault::new());
    let pairing = Arc::new(PairingSessions::new());
    let sessions = Arc::new(
        Sessions::new(
            Duration::from_secs(900),
            Duration::from_secs(43_200),
            Secret::new("admin-secret"),
            store.clone(),
        )
        .unwrap(),
    );
    let claims = Arc::new(Claims::default());
    let state = Arc::new(AdminState {
        store: store.clone(),
        manager: manager.clone(),
        usage: usage.clone(),
        pairing: pairing.clone(),
        control,
        profile: p,
        sessions: sessions.clone(),
        clock,
        tls,
        tls_reload,
        vault: vault.clone(),
        started_at: NOW,
        build: FIXTURE_BUILD_COMMIT,
        router: router_handle.clone(),
        catalog,
        body_capture_max_hours: BODY_CAPTURE_MAX_HOURS,
        session_expiry,
        non_companion_idle,
        bus: bus.clone(),
        ledger: ledger.clone(),
        old_totals: OldTotals::default(),
        metrics: metrics.clone(),
        pricing: pricing.clone(),
        tables,
        settings,
        engine: keepalive.clone(),
        attention: attention.clone(),
        readiness: Arc::new(Readiness {
            ledger: ledger.clone(),
            router: router_handle.clone(),
            store: store.clone(),
        }),
        claims: claims.clone(),
    });
    Parts {
        app: router(state),
        attention,
        attention_handles,
        bus,
        claims,
        clock_cell,
        db,
        keepalive,
        ledger,
        manager,
        pairing,
        pricing,
        relay,
        resolver,
        router: router_handle,
        sessions,
        store,
        up,
        usage,
        vault,
    }
}

/// Drives an unpaired slot to an exchanged pairing session and returns its id.
pub async fn exchanged_session_for(app: &Router, cookie: &str, account_id: &str) -> String {
    let started = json(
        post(
            app,
            "/admin/oauth/sessions",
            &format!(r#"{{"account_id":"{account_id}","login":"claude_ai"}}"#),
            Some(cookie),
        )
        .await,
    )
    .await;
    let id = started["id"].as_str().unwrap().to_string();
    let redirect = started["redirect_uri"].as_str().unwrap().to_string();
    let state = started["authorization_url"]
        .as_str()
        .unwrap()
        .split("state=")
        .nth(1)
        .unwrap()
        .to_string();
    let callback = post(
        app,
        &format!("/admin/oauth/sessions/{id}/callback"),
        &format!(r#"{{"url":"{redirect}?code=CODE123&state={state}"}}"#),
        Some(cookie),
    )
    .await;
    assert_eq!(callback.status(), StatusCode::OK);
    id
}

/// Starts a pairing with `new` for an id no row holds, drives it to the exchange and answers the session id.
pub async fn exchanged_session_for_new(
    app: &Router,
    cookie: &str,
    id: &str,
    label: &str,
) -> String {
    let started = post(
        app,
        "/admin/oauth/sessions",
        &format!(r#"{{"new":{{"id":"{id}","label":"{label}"}},"login":"claude_ai"}}"#),
        Some(cookie),
    )
    .await;
    assert_eq!(started.status(), StatusCode::CREATED, "the start with new");
    let started = json(started).await;
    let id = started["id"].as_str().unwrap().to_string();
    let redirect = started["redirect_uri"].as_str().unwrap().to_string();
    let state = started["authorization_url"]
        .as_str()
        .unwrap()
        .split("state=")
        .nth(1)
        .unwrap()
        .to_string();
    let callback = post(
        app,
        &format!("/admin/oauth/sessions/{id}/callback"),
        &format!(r#"{{"url":"{redirect}?code=CODE123&state={state}"}}"#),
        Some(cookie),
    )
    .await;
    assert_eq!(callback.status(), StatusCode::OK);
    id
}

async fn fake_control_plane(upstream_uuid: &str) -> FakeUpstream {
    FakeUpstream::start(vec![
        json_rule(
            "/api/oauth/claude_cli/roles",
            control_response(ControlFixture::Roles).to_vec(),
        ),
        json_rule(
            "/api/oauth/profile",
            as_account(control_response(ControlFixture::Profile), upstream_uuid),
        ),
        // The fake answers the first rule whose prefix starts the target, so the client's shape stands ahead of the
        // plain read, and it carries no block until a test or the capture sets one.
        json_rule(LIMIT_RESETS_PATH, br#"{"cedar_ember":null}"#.to_vec()),
        json_rule(
            "/api/oauth/usage",
            control_response(ControlFixture::Usage).to_vec(),
        ),
        json_rule(CLAIM_PATH, br#"{"result":"reset"}"#.to_vec()),
        json_rule(
            "/v1/models",
            br#"{"data":[{"id":"claude-sonnet-4-5","type":"model","capabilities":{"effort":{"high":{"supported":true},"low":{"supported":true},"medium":{"supported":true},"supported":true}}}]}"#.to_vec(),
        ),
        json_rule(
            "/v1/oauth/token",
            as_account(control_response(ControlFixture::Token), upstream_uuid),
        ),
    ])
    .await
}

fn json_rule(path_prefix: &str, body: Vec<u8>) -> Rule {
    Rule {
        path_prefix: path_prefix.into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body,
        },
    }
}

/// The fixtures name one upstream account; the account uuid is what the confirm checks compare, so
/// rewriting it is enough to make the fake answer as somebody else.
fn as_account(body: &[u8], uuid: &str) -> Vec<u8> {
    String::from_utf8(body.to_vec())
        .unwrap()
        .replace(ACCOUNT_UUID, uuid)
        .into_bytes()
}
