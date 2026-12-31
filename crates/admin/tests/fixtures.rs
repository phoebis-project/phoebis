//! Captures every GET route's answer over a seeded harness into `web/test/fixtures/`, and holds the committed
//! files to the live key shape so a route and its decoder cannot drift apart unnoticed.
mod common;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicI64;
use std::sync::Arc;
use std::time::Duration;

use common::{get, json, login, patch, post, wait_json};
use fake_upstream::stays_for;
use phoebis_bus::{
    AccountSelected, Event, FeatureCall, FeatureEnd, FeatureOutcome, Kind, Origin, RequestComplete,
    RequestObserved, RequestShape, ResponseFacts, Usage,
};
use phoebis_ledger::{
    AttemptRecord, BodyRecord, EventRecord, ExtraUsageSampleRecord, GuardrailMatchRecord,
    QuotaSampleRecord, Record, RequestRecord,
};
use phoebis_routing::{lane_key, ClientClass, HoldReason};
use phoebis_store::{
    AccountKind, AccountRow, AccountState, AttemptOutcome, CooldownScope, Identity, NewBundle,
    PinKey, Secret, StateCause, StorageKey, Store, SubscriptionRow,
};
use serde_json::{json as j, Value};

fn dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../web/test/fixtures")
}

/// One line per path and kind, depth first in key order: the path and the JSON kind (`null`, `boolean`, `integer`,
/// `float`, `string`, `array`, `object`). Each element of an array is walked under one path, and a line is written
/// once. Values are not compared: a value change is the decoder tests' business. The order and the kinds are compared,
/// since an answer rebuilt from a struct could move a key, turn an absence into a `null` or an integer into a float and
/// still hold the key set. A backslash, a `.` or a `[` in a key is escaped with a backslash, so a key cannot read as a
/// nested path.
fn shape(v: &Value) -> Vec<String> {
    fn walk(v: &Value, path: &str, out: &mut Vec<String>) {
        let kind = match v {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(n) if n.is_f64() => "float",
            Value::Number(_) => "integer",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        };
        out.push(format!("{path}: {kind}"));
        match v {
            Value::Object(m) => {
                for (k, v) in m {
                    let k = k
                        .replace('\\', "\\\\")
                        .replace('.', "\\.")
                        .replace('[', "\\[");
                    walk(v, &format!("{path}.{k}"), out);
                }
            }
            Value::Array(a) => {
                let mut seen = std::collections::HashSet::new();
                for element in a {
                    let mut lines = Vec::new();
                    walk(element, &format!("{path}[]"), &mut lines);
                    out.extend(lines.into_iter().filter(|line| seen.insert(line.clone())));
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(v, "$", &mut out);
    out
}

#[test]
fn shape_tells_a_moved_key_a_null_for_an_absence_and_a_float_for_an_integer_but_not_a_value() {
    let differ = [
        (
            j!({ "a": 1, "b": "x" }),
            j!({ "b": "x", "a": 1 }),
            "a moved key",
        ),
        (
            j!({ "a": 1, "b": null }),
            j!({ "a": 1 }),
            "a null for an absent key",
        ),
        (j!({ "a": 1.0 }), j!({ "a": 1 }), "a float for an integer"),
        (
            j!({ "a": { "b": 1 } }),
            j!({ "a": {}, "a.b": 1 }),
            "a dotted key for a nested one",
        ),
    ];
    for (left, right, what) in &differ {
        assert_ne!(
            shape(left),
            shape(right),
            "{what} leaves the shape unchanged"
        );
    }
    assert_eq!(
        shape(&j!({ "a": 1, "b": { "c": ["x"] }, "d": null })),
        shape(&j!({ "a": 2, "b": { "c": ["y", "z"] }, "d": null })),
        "the same keys, order and kinds differ in shape"
    );
}

#[test]
fn shape_reads_a_member_that_only_a_later_element_of_an_array_carries() {
    assert_ne!(
        shape(&j!({ "a": [{ "b": 1 }, { "b": 1 }] })),
        shape(&j!({ "a": [{ "b": 1 }, { "b": 1, "c": "x" }] })),
        "a member that only the second element carries leaves the shape unchanged"
    );
    assert_ne!(
        shape(&j!({ "a": [{ "b": null }, { "b": null }] })),
        shape(&j!({ "a": [{ "b": null }, { "b": 1 }] })),
        "a kind that the second element gives a member the first holds as null leaves the shape unchanged"
    );
}

/// Every secret this capture plants or the router mints for it, bound where it is created so a seed that
/// grows a new one has to name it here as well. The two literals are the harness's own configuration.
fn planted(tokens: &[&str], key_secrets: &[&str]) -> Vec<String> {
    let mut needles: Vec<String> = ["admin-secret", "sk-ant-"]
        .into_iter()
        .map(str::to_string)
        .collect();
    needles.extend(tokens.iter().map(|token| token.to_string()));
    needles.extend(key_secrets.iter().map(|secret| secret.to_string()));
    needles
}

/// These files are committed, so a capture that picked a credential up would publish it.
fn assert_no_secret(planted: &[String], name: &str, body: &Value) {
    let text = body.to_string();
    for secret in planted {
        assert!(
            !text.contains(secret.as_str()),
            "{name}: the captured body carries a secret"
        );
    }
}

fn hold(planted: &[String], name: &str, route: &str, body: Value) {
    let path = dir().join(format!("{name}.json"));
    assert_no_secret(planted, name, &body);
    let captured = j!({ "route": route, "body": body });
    if std::env::var_os("PHOEBIS_WRITE_FIXTURES").is_some() {
        std::fs::create_dir_all(dir()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&captured).unwrap() + "\n",
        )
        .unwrap();
        return;
    }
    let committed: Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|_| {
            panic!("{name}.json is missing; run with PHOEBIS_WRITE_FIXTURES=1")
        }))
        .unwrap();
    let committed = shape(&committed["body"]);
    let live = shape(&captured["body"]);
    if committed != live {
        let at = committed
            .iter()
            .zip(live.iter())
            .position(|(c, l)| c != l)
            .unwrap_or(committed.len().min(live.len()));
        panic!(
            "{name}: the committed fixture's shape differs from the live answer at entry {at}: committed {:?}, live {:?}. \
             A moved key, a null for an absence or a float for an integer is a defect of the route's answer. A new or \
             dropped key needs a re-capture and a decoder update.",
            committed.get(at),
            live.get(at)
        );
    }
}

/// A value past its field's type fails the body's parse, and that sentence names no bound, so such a probe keeps
/// its status alone.
const UNPARSED: &str = "body holds a member this route does not take, or a value of another type";
const POOL_ROUTE: &str = "PATCH /admin/pools/{id}";

/// The route's answer to every bound the console holds and to one past it: the keepalive policy's, the pool
/// engine's with its in-flight cap, and the model rule count's.
/// The burn average, the shed dwell, the slow-down's stretch and hold, the two ceilings and the shed cap are probed at
/// both edges of their bounds. A probe that sends another field beside the probed one names it under `with`, so a
/// replay sends the same body. An admitted probe is written back at once from the list read taken before the probes,
/// so each probe meets the seeded pool, as the captures after these do.
async fn bound_probes(app: &axum::Router, cookie: &str) -> Value {
    let pools = json(get(app, "/admin/pools", Some(cookie)).await).await;
    let pool = pools["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "main")
        .expect("the seeded pool is listed")
        .clone();

    // Each row: the path, the route, the field as the route names it, the value, the body, its restore, and the
    // other fields the body sends. The value is JSON, since the fractions' bounds are not whole.
    type Row = (
        &'static str,
        &'static str,
        String,
        Value,
        Value,
        Value,
        Option<Value>,
    );
    let mut table: Vec<Row> = Vec::new();
    for (field, min, max) in [
        ("max_idle_seconds", 0, 31_536_000),
        ("max_parked_seconds", 60, 604_800),
        ("scheduled_horizon_seconds", 60, 604_800),
    ] {
        let values = if min > 0 {
            vec![min, min - 1, max, max + 1]
        } else {
            vec![min, max, max + 1]
        };
        for value in values {
            table.push((
                "/admin/pools/main",
                POOL_ROUTE,
                format!("keepalive.{field}"),
                j!(value),
                j!({ "keepalive": { field: value } }),
                j!({ "keepalive": { field: pool["keepalive"][field] } }),
                None,
            ));
        }
    }
    for (field, values) in [
        ("burn_average_seconds", &[600_u64, 599, 7_200, 7_201][..]),
        ("shed_dwell_seconds", &[300, 299, 7_200, 7_201]),
        ("slow_down_stretch_seconds", &[60, 59, 18_000, 18_001]),
        ("slow_down_hold_seconds", &[1, 0, 300, 301]),
        ("retry_in_place_seconds", &[0, 300, 301]),
        ("overage_move_grace_minutes", &[0, 300, 301]),
        ("wind_down_minutes", &[0, 10_080, 10_081]),
        ("return_to_plan_dwell_seconds", &[0, 86_400, 86_401]),
        ("in_flight_cap", &[1, 0, 4_294_967_295, 4_294_967_296]),
    ] {
        for &value in values {
            table.push((
                "/admin/pools/main",
                POOL_ROUTE,
                field.into(),
                j!(value),
                j!({ field: value }),
                j!({ field: pool[field] }),
                None,
            ));
        }
    }
    for (field, values) in [
        ("five_hour_ceiling", [0.5, 0.49, 1.0, 1.01]),
        ("weekly_ceiling", [0.5, 0.49, 1.0, 1.01]),
        ("shed_cap", [0.1, 0.09, 1.0, 1.01]),
    ] {
        for value in values {
            table.push((
                "/admin/pools/main",
                POOL_ROUTE,
                field.into(),
                j!(value),
                j!({ field: value }),
                j!({ field: pool[field] }),
                None,
            ));
        }
    }
    for count in [256_usize, 257] {
        let rule = j!({ "pattern": "claude-haiku-*", "not": true });
        table.push((
            "/admin/pools/main",
            POOL_ROUTE,
            "model_rules".into(),
            j!(count),
            j!({ "model_rules": vec![rule; count] }),
            j!({ "model_rules": pool["model_rules"] }),
            None,
        ));
    }

    let mut probes = Vec::new();
    for (path, route, field, value, body, restore, with) in table {
        let response = patch(app, path, &body.to_string(), Some(cookie)).await;
        let status = response.status();
        let answer = json(response).await;
        let mut probe =
            j!({ "route": route, "field": field, "value": value, "status": status.as_u16() });
        if let Some(with) = with {
            probe["with"] = with;
        }
        if status.is_success() {
            let restored = patch(app, path, &restore.to_string(), Some(cookie)).await;
            assert_eq!(
                restored.status(),
                200,
                "{field} {value}: the stored value is written back"
            );
        } else if let Some(error) = answer["error"].as_str().filter(|e| *e != UNPARSED) {
            probe["error"] = j!(error);
        }
        probes.push(probe);
    }

    // The token carries the stamp, so it moves with it.
    let unstamped = |mut pool: Value| {
        let fields = pool.as_object_mut().unwrap();
        fields.remove("updated_at");
        fields.remove("revision");
        pool
    };
    let after = json(get(app, "/admin/pools", Some(cookie)).await).await;
    let restored = after["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "main")
        .unwrap()
        .clone();
    assert_eq!(
        unstamped(restored),
        unstamped(pool),
        "the probes leave the pool as seeded"
    );
    Value::Array(probes)
}

fn request(
    key_generation: i64,
    id: &str,
    at: i64,
    key: &str,
    session: &str,
    status: u16,
    outcome: &str,
) -> RequestRecord {
    RequestRecord {
        id: id.into(),
        received_at: at,
        finished_at: Some(at + 900),
        key_id: Some(key.into()),
        key_generation,
        pool_id: Some("main".into()),
        session_id: Some(session.into()),
        agent_id: Some("main".into()),
        model: "claude-sonnet-5-5".into(),
        canonical_model: "claude-sonnet-5-5".into(),
        stream: true,
        kind: "inference".into(),
        origin: "client".into(),
        status: Some(status),
        outcome: outcome.into(),
        attempts: 1,
        ttfb_ms: Some(120),
        ttfc_ms: Some(300),
        duration_ms: Some(900),
        error_code: (outcome != "succeeded").then(|| format!("upstream_{status}")),
        user_agent: Some("claude-cli/2.1.310 (external, cli)".into()),
        client: Some("claude-code/cli".into()),
        effort: Some("high".into()),
        thinking_type: Some("enabled".into()),
        thinking_budget: Some(31_999),
        max_tokens: Some(32_000),
        tool_count: 12,
        system_blocks: 4,
        message_count: 1,
        context_edits: "clear_thinking_20251015".into(),
        stream_end_at: Some(at + 850),
        cache_marker: Some(true),
        ..Default::default()
    }
}

fn attempt(id: &str, n: u32, account: &str, status: u16, outcome: &str, at: i64) -> AttemptRecord {
    AttemptRecord {
        request_id: id.into(),
        attempt: n,
        account_id: account.into(),
        account_kind: AccountKind::Oauth,
        started_at: at,
        finished_at: Some(at + 400),
        ttfb_ms: Some(120),
        upstream_status: Some(status),
        upstream_request_id: Some(format!("req_{id}_{n}")),
        upstream_message_id: (status == 200).then(|| format!("msg_{id}_{n}")),
        outcome: outcome.into(),
        input_tokens: Some(1_000),
        output_tokens: Some(100),
        cache_read_tokens: Some(500),
        cache_write_5m_tokens: Some(200),
        thinking_tokens: Some(40),
        web_search_requests: Some(0),
        web_fetch_requests: Some(0),
        stop_reason: Some("end_turn".into()),
        speed: Some("standard".into()),
        inference_geo: Some("us".into()),
        cache_miss_reason: Some("none".into()),
        ratelimit_5h_utilization: Some(0.4),
        ratelimit_5h_reset: Some(at + 3_600_000),
        written_at: Some(at + 30),
        ..Default::default()
    }
}

/// Seeds every id and secret the capture mints, so two captures at one head write the same bytes.
const FIXTURE_SEED: u64 = 0x0123_4567_89ab_cdef;

/// The capture's storage key. The account rows' companion ids are digested under it, so a key drawn per run would
/// rewrite them on every capture.
const FIXTURE_STORAGE_KEY: &str =
    "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The ledger mirror's tick under the capture, short so each wait for its copy of the seed's registry writes costs
/// milliseconds where the default's tick costs 5 s.
const MIRROR_POLL: Duration = Duration::from_millis(10);

/// The capture pricer's factor for the Fable week: the part of `business`'s expected Fable use that a reservation holds
/// back from its 7-day room.
const FABLE_FACTOR: f64 = 0.25;

/// The share of the Fable week in `business`'s one seeded clock hour, the peak hour that a reservation reads.
const FABLE_HOUR_SHARE: f64 = 0.01;

/// The model of the burning pin of `slowed-plan`, which no other pin of the capture draws.
const SLOWED_MODEL: &str = "claude-sonnet-4-6";

/// The model of the pin of `s-marked`, which no other pin of the capture draws.
const MARKED_MODEL: &str = "claude-fable-5-2";

/// The capture's burn rate: one input token a second burns the whole window an hour, on the 5-hour window of two models
/// alone. That of `SLOWED_MODEL` is the one the slow-down's stretch test reads, and that of `MARKED_MODEL` the one the
/// round on `business` fires on. The marked pin's burn reads nothing at the capture's instant, so the 5-hour window of
/// `business`, which the spent story reads at its wall, holds no priced burn there. Every other pin and window prices
/// nothing, as the harness's pricer answers without a rate, so no other pin's figures move.
fn seeded_rate(
    window: &str,
    _entrypoint: Option<&str>,
    _tier: &str,
    model: &str,
    burn: &phoebis_store::PinBurn,
    _at: i64,
) -> Option<f64> {
    matches!(
        (model, window),
        (SLOWED_MODEL | MARKED_MODEL, phoebis_routing::FIVE_HOUR)
    )
    .then(|| burn.input / 3_600.0)
}

/// Waits until the ledger's mirror has copied the newest registry change past `baseline`, the store's newest change id
/// when the rig built its parts. The mirror copies on a tick of its own, so without the wait the rows a later write
/// lands take their ids from the host's speed. The newest change is matched by its `at`, `kind` and `target`, and the
/// wait ends once the events hold as many rows of those three as the changes past `baseline` do, so an earlier change
/// that shares them cannot end it early, and a `registry_changed` row the seed records by hand at another instant is
/// not waited for.
async fn mirror_caught_up(parts: &common::Full, baseline: u64) {
    let changes = parts
        .store
        .registry_changes_after(baseline, usize::MAX >> 1)
        .unwrap();
    let Some(newest) = changes.last() else {
        return;
    };
    let alike = changes
        .iter()
        .filter(|c| c.at == newest.at && c.kind == newest.kind && c.target == newest.target)
        .count() as i64;
    fake_upstream::wait_for(Duration::from_secs(15), || {
        let mirrored = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events WHERE kind = 'registry_changed' AND at = ?1 \
                     AND json_extract(detail, '$.kind') = ?2 AND json_extract(detail, '$.target') = ?3",
                    rusqlite::params![newest.at, newest.kind, newest.target],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        (mirrored >= alike).then_some(())
    })
    .await;
}

/// Waits until the ledger holds `count` events of `kind` whose `column` reads `value`. A write that lands its row on
/// its own task, as the router's events and the mirror's rows do, is waited for before the next one, so the rows keep
/// their order and their ids on every capture.
async fn events_landed(parts: &common::Full, kind: &str, column: &str, value: &str, count: i64) {
    let query = format!("SELECT COUNT(*) FROM events WHERE kind = ?1 AND {column} = ?2");
    fake_upstream::wait_for(Duration::from_secs(5), || {
        let landed = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(&query, rusqlite::params![kind, value], |r| {
                    r.get::<_, i64>(0)
                })?)
            })
            .unwrap();
        (landed == count).then_some(())
    })
    .await;
}

#[tokio::test]
async fn every_route_is_captured_and_holds_its_shape() {
    // `StorageKey` reads a fixed key from a file alone.
    let key_dir = tempfile::tempdir().unwrap();
    let key_file = key_dir.path().join("storage.key");
    std::fs::write(&key_file, FIXTURE_STORAGE_KEY).unwrap();
    // The private mode the key reader expects, so the read warns nothing.
    std::fs::set_permissions(&key_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let key = StorageKey::from_file(&key_file).unwrap();
    let clock_cell = Arc::new(AtomicI64::new(common::NOW));
    let store = Arc::new(Store::open_in_memory(&key, common::clock_of(&clock_cell)).unwrap());
    // The hour lands only for an account the store holds, and the router reads the hours once, at its start inside the
    // builder, so the accounts and the hour stand ahead of it and the builder seeds no account of its own.
    common::seed_accounts(&store, None);
    let hour_landed = store
        .write_routing(|tx| {
            tx.upsert_model_week_hour(&phoebis_store::ModelWeekHourRow {
                account_id: "business".into(),
                incarnation: 1,
                window: phoebis_routing::SEVEN_DAY_FABLE.into(),
                hour: common::NOW / 3_600_000 - 1,
                share: FABLE_HOUR_SHARE,
            })
        })
        .unwrap();
    assert!(hour_landed, "the Fable hour lands on the seeded account");
    // Both tokens are bound rather than written inline, so the no-secret guard reads the exact values this seed plants.
    let access_token = "oat-fixture";
    let refresh_token = "ort-fixture";
    // A pair of `worn-plan`'s own, so the fake answers its reads apart from the accounts that share the pair above.
    let worn_access_token = "oat-worn";
    let worn_refresh_token = "ort-worn";
    // A Max 5x account that the pool `slowed` below slows, so the account fixtures carry the slow-down entry the router
    // writes, its `slow_down` the one member of an account row that no other seed gives a value. Paired on the seed's
    // two bound tokens with its tier named ahead of the router's start, so the snapshot the router loads holds it and
    // the mirror counts no pairing of it. The capture's one account on its tier.
    store
        .insert_account(&AccountRow {
            label: "Slowed plan".into(),
            identity: Some(Identity {
                account_uuid: "00000000-0000-4000-8000-000000000013".into(),
                email: "slowed@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000014".into()),
            }),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("slowed-plan", AccountKind::Oauth)
        })
        .unwrap();
    store
        .commit_credentials(
            "slowed-plan",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(access_token),
                refresh_token: Some(Secret::new(refresh_token)),
                issued_at: common::NOW,
                expires_at: common::NOW + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    store.set_profile(
        "slowed-plan",
        r#"{"account":{"uuid":"p","email":"slowed@example.invalid","display_name":"Slowed"},"organization":{"uuid":"q","name":"Slowed Org","organization_type":"claude_max","billing_type":"stripe_subscription","rate_limit_tier":"default_claude_max_5x","has_extra_usage_enabled":false}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_max_5x".into()),
            since: None,
            trial_ends_at: None,
        },
    ).unwrap();
    // A Max 20x account whose 5-hour window reads past its pool's ceiling at the capture, the first member of the pool
    // `runway`, so the session fixtures carry a bounded runway. Paired on the seed's two bound tokens with its tier
    // named ahead of the router's start, as `slowed-plan` is, so the snapshot the router loads holds it and the mirror
    // counts no pairing of it.
    store
        .insert_account(&AccountRow {
            label: "Runway plan".into(),
            identity: Some(Identity {
                account_uuid: "00000000-0000-4000-8000-000000000015".into(),
                email: "runway@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000016".into()),
            }),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("runway-plan", AccountKind::Oauth)
        })
        .unwrap();
    store
        .commit_credentials(
            "runway-plan",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(access_token),
                refresh_token: Some(Secret::new(refresh_token)),
                issued_at: common::NOW,
                expires_at: common::NOW + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    store.set_profile(
        "runway-plan",
        r#"{"account":{"uuid":"r","email":"runway@example.invalid","display_name":"Runway"},"organization":{"uuid":"w","name":"Runway Org","organization_type":"claude_max","billing_type":"stripe_subscription","rate_limit_tier":"default_claude_max_20x","has_extra_usage_enabled":false}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_max_20x".into()),
            since: None,
            trial_ends_at: None,
        },
    ).unwrap();
    // The second member of the pool `runway`, which its key's session fails over from, since an account stands in one
    // pool alone. Paired as `runway-plan` is, with no profile: no answer on it carries usage, so no figure reads its
    // plan.
    store
        .insert_account(&AccountRow {
            label: "Spare plan".into(),
            identity: Some(Identity {
                account_uuid: "00000000-0000-4000-8000-000000000017".into(),
                email: "spare@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000018".into()),
            }),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("spare-plan", AccountKind::Oauth)
        })
        .unwrap();
    store
        .commit_credentials(
            "spare-plan",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(access_token),
                refresh_token: Some(Secret::new(refresh_token)),
                issued_at: common::NOW,
                expires_at: common::NOW + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    // `worn-plan`: a Max 20x account on its own token pair whose row carries the members no other account gives a
    // value: a trial's end, an overage, a refresh's last instant and error, a poll's backoff and a blocked limit reset.
    // Paired ahead of the router's start as `slowed-plan` is, so the mirror counts no pairing of it, and its id sorts
    // after `usage-seat`, so the account list keeps its rows' places.
    store
        .insert_account(&AccountRow {
            label: "Worn plan".into(),
            identity: Some(Identity {
                account_uuid: "00000000-0000-4000-8000-000000000019".into(),
                email: "worn@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000020".into()),
            }),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("worn-plan", AccountKind::Oauth)
        })
        .unwrap();
    store
        .commit_credentials(
            "worn-plan",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(worn_access_token),
                refresh_token: Some(Secret::new(worn_refresh_token)),
                issued_at: common::NOW,
                expires_at: common::NOW + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    // The row comes from the document through the parser the pairing reads it with, so the two cannot part.
    let worn_profile = phoebis_oauth::parse_profile(
        br#"{"account":{"uuid":"x","email":"worn@example.invalid","display_name":"Worn"},"organization":{"uuid":"y","name":"Worn Org","organization_type":"claude_max","billing_type":"stripe_subscription","rate_limit_tier":"default_claude_max_20x","has_extra_usage_enabled":true,"subscription_created_at":"2026-08-29T10:40:00Z","claude_code_trial_ends_at":"2026-10-14T12:16:40Z"}}"#,
    )
    .unwrap();
    store
        .set_profile(
            "worn-plan",
            &worn_profile.raw.to_string(),
            &worn_profile.subscription,
        )
        .unwrap();
    // `zero-balance`: an API-key slot in no pool whose credit balance the upstream refuses below, so the account
    // fixtures carry a funding retry, which the relay marks on an API-key account alone. Its id sorts after
    // `worn-plan`, so the account list keeps its rows' places.
    store
        .insert_account(&AccountRow {
            label: "Zero balance".into(),
            ..AccountRow::for_tests("zero-balance", AccountKind::ApiKey)
        })
        .unwrap();
    store
        .set_api_key_secret("zero-balance", &Secret::new(common::API_KEY))
        .unwrap();
    // `business` and `direct` read bound on `claude-fable-5`, the model of `s-dropped` and of no other pin, so that pin's
    // move to `direct` drops the thinking it holds of `business` and the pin fixtures carry a drop's size and cost, two
    // members that no other seed gives a value. Stored ahead of the router's start, which loads the pairs once.
    store
        .write_routing(|tx| {
            tx.replace_thinking_binding(&phoebis_store::ThinkingBindingRow {
                model: "claude-fable-5".into(),
                account_a: "business".into(),
                incarnation_a: 1,
                account_b: "direct".into(),
                incarnation_b: 1,
                bound: true,
                observed_at: common::NOW - 20 * 3_600_000,
                reason: None,
            })
        })
        .unwrap();
    // The web's arithmetic tests work their figures out by hand from the round numbers of the test tables' first
    // entry, so they read the price route over those tables at an instant inside it. Its harness is built and logged in
    // ahead of the seed below, since both draw from the seeded source.
    let test_tables = {
        let clock_cell = Arc::new(AtomicI64::new(phoebis_ledger::test_tables::JANUARY_2026));
        let store = Arc::new(
            Store::open_in_memory(&StorageKey::generate(), common::clock_of(&clock_cell)).unwrap(),
        );
        let tables = common::admin_parts_full_test_tables(Some((store, clock_cell))).await;
        let cookie = login(&tables.app, "admin-secret").await;
        let response = get(&tables.app, "/admin/pricing", Some(&cookie)).await;
        assert_eq!(
            response.status(),
            200,
            "the price route over the test tables"
        );
        json(response).await
    };
    let parts = common::admin_parts_full_on_polled_rated(
        store,
        clock_cell,
        MIRROR_POLL,
        FABLE_FACTOR,
        seeded_rate,
    )
    .await;
    // The mirror's own starting point, since the harness writes the registry before it spawns the ledger and never
    // after.
    let baseline = parts
        .store
        .newest_registry_change_id()
        .unwrap()
        .unwrap_or(0);
    // Ahead of the login, since the login mints the session id `session.json` reads. The seeded source is
    // process-wide, so the repeat holds while this case is the binary's one minting test: a second one running beside
    // it would draw from the same generator and move every id after its first mint.
    phoebis_oauth::random::seed(FIXTURE_SEED);
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let app = &parts.app;
    // The full harness leaves its subscription slot unpaired; every page these fixtures feed draws a paired
    // account, so the capture pairs it the way a finished login would.
    parts
        .store
        .set_identity(
            "business",
            &Identity {
                account_uuid: common::ACCOUNT_UUID.into(),
                email: "test@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000002".into()),
            },
        )
        .unwrap();
    parts
        .store
        .set_state("business", AccountState::Ready, StateCause::Paired)
        .unwrap();
    // Far from expiry, so reading usage never triggers a refresh of its own against the fake.
    parts
        .store
        .commit_credentials(
            "business",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(access_token),
                refresh_token: Some(Secret::new(refresh_token)),
                issued_at: now,
                expires_at: now + 3_600_000,
                refresh_expires_at: None,
                // Both features' scopes, so the account fixtures carry a row that grants each feature beside the
                // seat's, which grants Artifacts alone.
                scopes: "user:profile user:inference user:mcp_servers".into(),
            },
        )
        .unwrap();
    parts.store.set_profile(
        "business",
        r#"{"account":{"uuid":"u","email":"business@example.invalid","display_name":"Biz","has_claude_max":true},"organization":{"uuid":"o","name":"Biz Org","organization_type":"claude_max","billing_type":"stripe_subscription","rate_limit_tier":"default_claude_max_20x","has_extra_usage_enabled":true,"plan_display_name":"Ultra","subscription_created_at":"2026-03-14T10:00:00Z"}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_max_20x".into()),
            since: Some(1_773_482_400_000),
            trial_ends_at: None,
        },
    ).unwrap();
    // A usage-based Enterprise seat beside the plan account, paired and classed from its stored profile, so the
    // account and pool fixtures carry the class on a row that holds it. It shares the seed's two bound tokens, which
    // the no-secret guard already reads.
    parts
        .store
        .insert_account(&AccountRow {
            label: "Seat".into(),
            identity: Some(Identity {
                account_uuid: "00000000-0000-4000-8000-000000000003".into(),
                email: "seat@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000004".into()),
            }),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("usage-seat", AccountKind::Oauth)
        })
        .unwrap();
    parts
        .store
        .commit_credentials(
            "usage-seat",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(access_token),
                refresh_token: Some(Secret::new(refresh_token)),
                issued_at: now,
                expires_at: now + 3_600_000,
                // Two days before the refresh token's end, inside the attention list's three days, so the captured
                // list holds the item and the account list the end.
                refresh_expires_at: Some(now + 2 * 86_400_000),
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    parts.store.set_profile(
        "usage-seat",
        r#"{"account":{"uuid":"s","email":"seat@example.invalid","display_name":"Seat"},"organization":{"uuid":"e","name":"Enterprise Org","organization_type":"claude_enterprise","rate_limit_tier":"default_claude_zero","seat_tier":"enterprise_usage_based","has_extra_usage_enabled":true}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_zero".into()),
            since: None,
            trial_ends_at: None,
        },
    ).unwrap();
    // Three accounts in no pool, each paired on the seed's two bound tokens, whose limit reset blocks the capture reads
    // below: a reset on a cooldown, one that ends inside the warning's days and one used. No profile and no plan-ended
    // flag, since the flag takes an account out of the set the poll asks, and its row then answers no block.
    for (id, label, account_uuid, email, organization_uuid) in [
        (
            "reset-cooldown",
            "Reset cooldown",
            "00000000-0000-4000-8000-000000000007",
            "cooldown@example.invalid",
            "00000000-0000-4000-8000-000000000008",
        ),
        (
            "reset-ending",
            "Reset ending",
            "00000000-0000-4000-8000-000000000009",
            "ending@example.invalid",
            "00000000-0000-4000-8000-000000000010",
        ),
        (
            "reset-used",
            "Reset used",
            "00000000-0000-4000-8000-000000000011",
            "used@example.invalid",
            "00000000-0000-4000-8000-000000000012",
        ),
    ] {
        parts
            .store
            .insert_account(&AccountRow {
                label: label.into(),
                identity: Some(Identity {
                    account_uuid: account_uuid.into(),
                    email: email.into(),
                    organization_uuid: Some(organization_uuid.into()),
                }),
                state_cause: StateCause::Paired,
                ..AccountRow::for_tests(id, AccountKind::Oauth)
            })
            .unwrap();
        parts
            .store
            .commit_credentials(
                id,
                1,
                1,
                None,
                None,
                &NewBundle {
                    access_token: Secret::new(access_token),
                    refresh_token: Some(Secret::new(refresh_token)),
                    issued_at: now,
                    expires_at: now + 3_600_000,
                    refresh_expires_at: None,
                    scopes: "user:profile user:inference".into(),
                },
            )
            .unwrap();
    }
    // A free organization on the Pro tier, so the accounts fixtures carry the plan its type resolves to. It sits in a
    // pool of its own, apart from `main`, and shares the seed's two bound tokens as the seat does.
    parts
        .store
        .insert_account(&AccountRow {
            label: "Free".into(),
            identity: Some(Identity {
                account_uuid: "00000000-0000-4000-8000-000000000005".into(),
                email: "free@example.invalid".into(),
                organization_uuid: Some("00000000-0000-4000-8000-000000000006".into()),
            }),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("free-org", AccountKind::Oauth)
        })
        .unwrap();
    parts
        .store
        .commit_credentials(
            "free-org",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(access_token),
                refresh_token: Some(Secret::new(refresh_token)),
                issued_at: now,
                expires_at: now + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    const DAY: i64 = 86_400_000;
    let free_end = now - 8 * DAY;
    // Before its end the organization held Pro, and the head of its last request, three days before the end, read the
    // week under that plan, so the term-ended row the allowance capture carries answers the pair. The router stamps a
    // reading with the pair its snapshot holds as the reading lands, so the plan's document stands and a reload holds
    // the account by then. The reading names no reset: each reload's purge walks the clock, which would announce a
    // passed one.
    parts.store.set_profile(
        "free-org",
        r#"{"account":{"uuid":"f","email":"free@example.invalid","display_name":"Free"},"organization":{"uuid":"g","name":"Free Org","organization_type":"claude_pro","billing_type":"stripe_subscription","rate_limit_tier":"default_claude_ai","has_extra_usage_enabled":false}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_ai".into()),
            since: None,
            trial_ends_at: None,
        },
    ).unwrap();
    parts.router.reload().await.unwrap();
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "free-org".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: free_end - 3 * DAY,
                ..Default::default()
            }
            .with(
                "seven_day",
                phoebis_routing::WindowReading {
                    utilization: 0.3,
                    reset: None,
                    observed_at: free_end - 3 * DAY,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    parts.store.set_profile(
        "free-org",
        r#"{"account":{"uuid":"f","email":"free@example.invalid","display_name":"Free"},"organization":{"uuid":"g","name":"Free Org","organization_type":"claude_free","billing_type":"free","rate_limit_tier":"default_claude_ai","has_extra_usage_enabled":false}}"#,
        &SubscriptionRow {
            tier: Some("default_claude_ai".into()),
            since: None,
            trial_ends_at: None,
        },
    ).unwrap();
    // The free organization's term ended eight days ago, inside a week its reading below names, so the unused
    // allowance capture carries a term end. Set ahead of the pool's creation, whose reload brings it to the snapshot.
    parts
        .store
        .set_canceled(
            "free-org",
            phoebis_store::Cancellation::On {
                ends_at: Some(free_end),
            },
        )
        .unwrap();
    // The profile read a quarter hour after the end found the free document stored above and flagged the account, as
    // the poll does. No event is recorded, so the routing log's ids stand.
    assert!(parts
        .store
        .set_plan_ended("free-org", free_end + 900_000)
        .unwrap());
    // The mirror reads the accounts on its own tick, so the six pairings above land as transitions a tick later. No
    // await stands among the pairings, so on the test's current-thread runtime no tick falls between them, and one
    // tick carries all six in the order the store lists the accounts, by id. An await among them could split them
    // across ticks and swap their ids. They are waited for ahead of the pool's create, so their rows take the routing
    // log's first ids and the `written` figure `system.json` holds counts them in every capture.
    fake_upstream::wait_for(Duration::from_secs(15), || {
        let transitions = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events WHERE kind = 'account_state_changed' \
                     AND json_extract(detail, '$.cause') = 'paired'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        (transitions == 6).then_some(())
    })
    .await;
    // A cap under a quarter, so the pool answers one warning and the console draws a non-empty list. The pool selects
    // a connectors account and leaves Artifacts at none, and its key takes Artifacts from an account of its own and
    // inherits the connectors, so the pool, key and created key fixtures carry each arm of both members.
    post(app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"pace","affinity_ttl_seconds":600,"shed_cap":0.2,"members":[{"account_id":"business","priority":0,"budget_monthly_usd":30.0},{"account_id":"direct","priority":1,"budget_monthly_usd":50.0},{"account_id":"usage-seat","priority":2}],"keepalive":{"enabled":true},"body_capture_hours":24,"model_rules":[{"pattern":"claude-haiku-*","not":true}],"feature_accounts":{"connectors":"business"}}"#, Some(&cookie)).await;
    let created = json(post(app, "/admin/keys", r#"{"id":"desktop","label":"Desktop","pool_id":"main","model_rules":[{"pattern":"claude-opus-*","not":true}],"model_rules_mode":"extend","feature_accounts":{"artifacts":{"mode":"account","account_id":"usage-seat"}}}"#, Some(&cookie)).await).await;
    let key_secret = created["secret"]
        .as_str()
        .expect("a created key answers its secret once")
        .to_string();
    // The key's generation is the stamp the store gave it, read back rather than assumed.
    let key_generation = parts.store.api_key("desktop").unwrap().unwrap().created_at;
    let planted = planted(
        &[
            access_token,
            refresh_token,
            worn_access_token,
            worn_refresh_token,
        ],
        &[&key_secret],
    );
    let mut key_created = created.clone();
    // No fixture carries a secret shaped like a real one, so the stand-in stays whatever the capture mints.
    key_created["secret"] = j!("phoebis-fixture");
    hold(&planted, "key_created", "POST /admin/keys", key_created);
    // The free organization past its term end alone in a second pool, so the pool fixtures carry the word of a member
    // past its subscription's end, with a label after Main's so `main` stays the list's first pool. It follows the
    // key's create, which keeps the change log, and the routing log rows mirrored from it, in the order main, its key,
    // then this pool.
    let response = post(app, "/admin/pools", r#"{"id":"retired","label":"Retired","strategy":"priority","members":[{"account_id":"free-org","priority":0}]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the second pool is created");
    // One guardrail observing on the pool and one enforcing on the key, so the matches the request rows below carry
    // name registry rows and the pool's and the key's answers carry both lists. The first comes from the preset, so
    // the guardrail fixtures carry the stamp the console reads.
    let response = post(app, "/admin/guardrails", r#"{"id":"subagent-status-summary","preset":"subagent-status-summary","description":"The status line fork the client sends for each running subagent.","pools":["main"]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the observing guardrail is created");
    hold(
        &planted,
        "guardrail_created",
        "POST /admin/guardrails",
        json(response).await,
    );
    let response = post(app, "/admin/guardrails", r#"{"id":"large-auxiliary","name":"Large auxiliary requests","description":"Auxiliary requests that ask for more than 4096 output tokens.","mode":"enforce","conditions":[{"subject":"request_class","operator":"equals","value":"auxiliary"},{"subject":"body","operator":"gt","path":"max_tokens","value":"4096"}],"keys":["desktop"]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the enforcing guardrail is created");
    // A guardrail on a header, attached to nothing, so the guardrail fixtures carry the condition's header name. Its id
    // and name sort after the two above, so the lists keep their rows' places.
    let response = post(app, "/admin/guardrails", r#"{"id":"unflagged-beta","name":"Unflagged beta requests","description":"Requests that name no beta.","conditions":[{"subject":"header","operator":"absent","name":"anthropic-beta"}]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the header guardrail is created");
    // The pool `wake` over `worn-plan` with the keepalive's two park bounds and a member's day budget beside a month's
    // that the member's overage below reaches, and its key `wall` with each member a key's create takes, so the pool,
    // key and created key fixtures carry them. Its label sorts after Slowed's and the key's after Tablet's, so the
    // lists keep their rows' places. The key is used, rotated, used under its retired secret and revoked, as the store
    // writes each of the four when the relay authenticates a request and when the routes rotate and revoke.
    let response = post(app, "/admin/pools", r#"{"id":"wake","label":"Wake","strategy":"pace","members":[{"account_id":"worn-plan","priority":0,"budget_daily_usd":5.0,"budget_monthly_usd":0.001}],"keepalive":{"enabled":true,"max_parked_seconds":1800,"scheduled_horizon_seconds":900}}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the pool wake is created");
    let wall = json(post(app, "/admin/keys", r#"{"id":"wall","label":"Wall","pool_id":"wake","notes":"The hallway display","expires_at":1794313000000,"body_capture_hours":12}"#, Some(&cookie)).await).await;
    let wall_secret = wall["secret"]
        .as_str()
        .expect("a created key answers its secret once")
        .to_string();
    let wall_generation = parts.store.api_key("wall").unwrap().unwrap().created_at;
    // The relay stamps a key's use at authentication, ahead of a request's first ledger record, so a request in flight
    // leaves a key used with no request row.
    parts
        .store
        .touch_api_key("wall", now - 600_000, false, None)
        .unwrap();
    let rotated = json(post(app, "/admin/keys/wall/rotate", "", Some(&cookie)).await).await;
    let wall_rotated_secret = rotated["secret"]
        .as_str()
        .expect("a rotation answers its new secret once")
        .to_string();
    parts
        .store
        .touch_api_key("wall", now, true, rotated["rotated_at"].as_i64())
        .unwrap();
    let planted = crate::planted(
        &[
            access_token,
            refresh_token,
            worn_access_token,
            worn_refresh_token,
        ],
        &[&key_secret, &wall_secret, &wall_rotated_secret],
    );
    let mut wall_created = wall.clone();
    wall_created["secret"] = j!("phoebis-fixture");
    hold(
        &planted,
        "key_created_full",
        "POST /admin/keys",
        wall_created,
    );
    // The rotation answers the created key's fields with the use before it and its own instant.
    let mut wall_rotated = rotated.clone();
    wall_rotated["secret"] = j!("phoebis-fixture");
    hold(
        &planted,
        "key_rotated",
        "POST /admin/keys/wall/rotate",
        wall_rotated,
    );
    mirror_caught_up(&parts, baseline).await;
    // `worn-plan`'s reads, each answered by a rule of its own token: a usage body with each figure of the extra usage
    // and the Fable week with its share, a limit reset that the upstream blocks, and a listing whose model names its
    // token limits, then the listing's read failing and the usage read held by a 429. The limit resets' rule stands
    // ahead of the usage read's, whose path its own starts with, since the fake answers the first rule that matches.
    parts.up.add_credential_rule(
        worn_access_token,
        common::LIMIT_RESETS_PATH,
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"cedar_ember":{"eligible":true,"grants":[{"clears":["seven_day_overage_included"],"ends_at":"2026-12-01T00:00:00Z","id":"rg-worn-1","label":"Launch reset","resets_left":1,"resets_total":1,"starts_at":"2026-10-01T00:00:00Z","unavailable_reason":"needs_limit","usable_now":false}]}}"#.to_vec(),
        },
    );
    parts.up.add_credential_rule(
        worn_access_token,
        "/api/oauth/usage",
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"five_hour":{"utilization":20.0,"resets_at":"2026-10-11T15:00:00Z"},"seven_day":{"utilization":30.0,"resets_at":"2026-10-15T12:00:00Z"},"limits":[{"kind":"weekly_scoped","scope":{"model":{"display_name":"Fable 5"}},"percent":10.0,"resets_at":"2026-10-15T12:00:00Z"}],"weekly_scoped_shares":[{"limit_index":0,"used_percent_of_weekly":12.0}],"extra_usage":{"is_enabled":false,"monthly_limit":2000,"used_credits":150,"utilization":7.5,"currency":"USD","disabled_reason":"out_of_credits"}}"#.to_vec(),
        },
    );
    parts.up.add_credential_rule(
        worn_access_token,
        "/v1/models",
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"data":[{"id":"claude-sonnet-4-5","type":"model","display_name":"Claude Sonnet 4.5","created_at":"2025-09-29T00:00:00Z","max_input_tokens":1000000,"max_tokens":64000}]}"#.to_vec(),
        },
    );
    parts.usage.poll_reporting("worn-plan").await.unwrap();
    let read = parts.usage.limit_resets("worn-plan").await.unwrap();
    assert!(read.is_some(), "the fake answers worn-plan's block");
    let response = get(app, "/admin/accounts/worn-plan/catalog", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "worn-plan's listing answers");
    hold(
        &planted,
        "account_catalog_limits",
        "GET /admin/accounts/worn-plan/catalog",
        json(response).await,
    );
    parts.up.push_credential_rule(
        worn_access_token,
        "/v1/models",
        fake_upstream::Respond::Json {
            status: 500,
            headers: vec![],
            body: br#"{"type":"error","error":{"type":"api_error","message":"Internal server error"}}"#.to_vec(),
        },
    );
    let response = get(
        app,
        "/admin/accounts/worn-plan/catalog?refresh=1",
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), 200, "worn-plan's failed listing answers");
    hold(
        &planted,
        "account_catalog_failed",
        "GET /admin/accounts/worn-plan/catalog?refresh=1",
        json(response).await,
    );
    parts.up.push_credential_rule(
        worn_access_token,
        "/api/oauth/usage",
        fake_upstream::Respond::Json {
            status: 429,
            headers: vec![],
            body:
                br#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#
                    .to_vec(),
        },
    );
    let _ = parts.usage.poll_reporting("worn-plan").await;
    // The poll's row of the extra usage it read, as the poll stores one, with the reason the credits stand off.
    parts
        .db
        .insert_samples(
            &[],
            Some(&ExtraUsageSampleRecord {
                account_id: "worn-plan".into(),
                bucket: phoebis_ledger::bucket_of(now - 60_000),
                is_enabled: false,
                in_use: Some(false),
                monthly_limit: Some(2_000),
                used_credits: Some(150),
                utilization: Some(0.075),
                currency: Some("USD".into()),
                disabled_reason: Some("out_of_credits".into()),
                overage_reset: None,
                source: phoebis_ledger::SampleSource::Poll,
                spend_limit_minor: None,
                spend_used_minor: None,
                spend_percent: None,
                spend_currency: None,
                spend_exponent: None,
            }),
        )
        .unwrap();
    // The hold the 429 set refuses the limit resets read too, which answers the sentence beside the stored member.
    let response = post(
        app,
        "/admin/accounts/worn-plan/limit-resets/read",
        "",
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), 200, "the held read answers");
    hold(
        &planted,
        "account_limit_resets_held",
        "POST /admin/accounts/worn-plan/limit-resets/read",
        json(response).await,
    );
    let response = get(app, "/admin/accounts/worn-plan/usage", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "worn-plan's usage answers");
    hold(
        &planted,
        "account_usage_held",
        "GET /admin/accounts/worn-plan/usage",
        json(response).await,
    );
    // An account the poll never read answers the poll's sentence in place of a snapshot.
    let response = get(app, "/admin/accounts/reset-cooldown/usage", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "reset-cooldown's usage answers");
    hold(
        &planted,
        "account_usage_unread",
        "GET /admin/accounts/reset-cooldown/usage",
        json(response).await,
    );
    let worn = parts.store.account("worn-plan").unwrap().unwrap();
    // `s9-wake`: a companion session under `wall` whose main ran one turn on `worn-plan` an hour back and then parked
    // on a background command and a scheduled wake, with the person seen at the terminal since, so the session fixtures
    // carry its presence, the recipe fixtures its park, and the engine's tick probes the turn's entry through the relay
    // ahead of its expiry. The turn and the probe run on a clock stepped back to their instants, and no admin route is
    // asked while it stands. Its id sorts after `s9-quiet`, and it runs ahead of `worn-plan`'s refresh failure and
    // overage below, so the probe finds the account as the turn left it.
    parts.up.add_credential_rule(
        worn_access_token,
        "/v1/messages",
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"id":"msg_probe_wake","type":"message","role":"assistant","model":"claude-sonnet-5","content":[],"stop_reason":"max_tokens","stop_sequence":null,"usage":{"input_tokens":4,"cache_read_input_tokens":2000,"cache_creation_input_tokens":0,"output_tokens":0}}"#.to_vec(),
        },
    );
    // The probe runs a minute and forty seconds before the routing log's hour, since the relay names a relayed request
    // by a random id that a decision row of the hour would carry into the capture. For the same reason no tick runs
    // once the clock is back at the capture's instant: it would probe the parked recipe again inside the hour, so the
    // recipe stands retained past its next probe.
    let wake_probe_at = now - 3_700_000;
    let wake_turn_at = wake_probe_at - 250_000;
    parts
        .clock_cell
        .store(wake_turn_at, std::sync::atomic::Ordering::SeqCst);
    common::report_as_the_mod(
        &parts.keepalive,
        &wall_rotated_secret,
        j!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s9-wake",
            "instance_id": "i-wake",
            "sequence": 1
        }),
    )
    .await;
    let wake_snapshot = parts.router.snapshot();
    let wall_row = wake_snapshot
        .key("wall")
        .expect("the wall key is in the snapshot")
        .clone();
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            key_id: "wall".into(),
            key_generation: wall_generation,
            candidates: phoebis_routing::resolve(
                &wake_snapshot,
                &wall_row,
                "claude-sonnet-5",
                "claude-sonnet-5",
            )
            .expect("the wake pool allows claude-sonnet-5"),
            now: wake_turn_at,
            received_at: wake_turn_at,
            ..asked(&parts, key_generation, "r-wake", 1, Some("s9-wake"))
        })
        .await
        .unwrap();
    let wake_pin = match &answer.result {
        phoebis_routing::SelectResult::Selected(selection) => selection
            .pin
            .clone()
            .expect("a session's selection holds a pin"),
        other => panic!("worn-plan answers the wake session's turn, not {other:?}"),
    };
    drop(answer);
    events_landed(&parts, "pin_created", "session_id", "s9-wake", 1).await;
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: wake_pin,
            now: wake_turn_at + 900,
            usage: Some(phoebis_routing::PinUsage {
                input: 2_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    parts.keepalive.observe(Event::RequestObserved(RequestObserved {
        request_id: "k-wake".into(),
        origin: Origin::Client,
        kind: Kind::Inference,
        key_id: Some("wall".into()),
        key_generation: wall_generation,
        pool_id: Some("wake".into()),
        session_id: Some("s9-wake".into()),
        agent_id: Some("main".into()),
        parent_agent_id: None,
        instance_id: None,
        model: "claude-sonnet-5".into(),
        canonical_model: "claude-sonnet-5".into(),
        wire_model: "claude-sonnet-5".into(),
        stream: false,
        headers: vec![
            ("x-api-key".into(), wall_rotated_secret.clone()),
            ("content-type".into(), "application/json".into()),
            ("user-agent".into(), "claude-cli/2.1.310 (external, cli)".into()),
            ("x-claude-code-session-id".into(), "s9-wake".into()),
            ("x-claude-code-request-class".into(), "main".into()),
        ],
        body: bytes::Bytes::from(
            r#"{"model":"claude-sonnet-5","max_tokens":10,"messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s9-wake\"}"}}"#,
        ),
        body_len: 193,
        body_capture_hours: 0,
        shape: RequestShape::default(),
        static_hash: None,
        boundaries: Vec::new().into(),
        marked: Vec::new().into(),
        client: phoebis_bus::ClientFacts::default(),
        auto_mode: None,
        fork: phoebis_bus::Fork::default(),
        presented_retired: false,
        rotation_at: None,
        guardrail_id: None,
        guardrails: Vec::new(),
        received_at: wake_turn_at,
        fallback_digest: None,
        cache_marker: false,
    }));
    parts
        .keepalive
        .observe(Event::AccountSelected(AccountSelected {
            request_id: "k-wake".into(),
            attempt: 1,
            account_id: "worn-plan".into(),
            incarnation: worn.incarnation,
            account_kind: "oauth".into(),
            usage_based: false,
            pin_epoch: Some(1),
            started_at: wake_turn_at,
            cache_ttl_ms: None,
            prev_req: None,
            selection: None,
            previous_input_tokens: None,
            entry_expired: None,
            agent_released: None,
            keepalive_stopped: None,
        }));
    parts
        .keepalive
        .observe(Event::RequestComplete(RequestComplete {
            request_id: "k-wake".into(),
            key_id: Some("wall".into()),
            pool_id: Some("wake".into()),
            origin: Origin::Client,
            kind: Kind::Inference,
            attempt: 1,
            account_id: Some("worn-plan".into()),
            outcome: phoebis_bus::Outcome::Succeeded,
            status: 200,
            usage: Some(Usage {
                cache_write_5m_tokens: Some(2_000),
                ..Default::default()
            }),
            response: ResponseFacts::default(),
            ttfb_ms: None,
            ttfc_ms: None,
            error_code: None,
            client_drift: None,
            client_contract: None,
            client_version: None,
            response_bytes: None,
            response_chunks: None,
            held: None,
            diagnostics: None,
            thinking_diagnostics: None,
            message_id: Some("msg_k-wake_1".into()),
            skipped_events: 0,
            interruption: None,
            classifier: None,
            finished_at: wake_turn_at,
        }));
    // Each report names no generation, so it learns the current one from the refusal, as the mod does.
    for (sequence, mut body) in [
        (
            2,
            j!({ "event": "activity", "agent_id": "main", "kind": "presence" }),
        ),
        (
            3,
            j!({ "event": "state", "agent_id": "main", "state": "parked", "park_kind": "both", "deadline": now + 1_200_000, "wake_at": now + 600_000 }),
        ),
    ] {
        body["protocol"] = 1.into();
        body["session_id"] = "s9-wake".into();
        body["instance_id"] = "i-wake".into();
        body["sequence"] = sequence.into();
        let (_, refused) =
            common::report_answer(&parts.keepalive, &wall_rotated_secret, &body).await;
        if let Some(generation) = refused["request_generation"].as_u64() {
            body["request_generation"] = generation.into();
        }
        common::report_as_the_mod(&parts.keepalive, &wall_rotated_secret, body).await;
    }
    // The poll's sample of the hour, as the probe's answer reads the window's figure, so the account's hour in the
    // analytics carries a 5-hour peak.
    parts
        .db
        .insert_samples(
            &[QuotaSampleRecord {
                account_id: "worn-plan".into(),
                bucket: phoebis_ledger::bucket_of(wake_turn_at),
                window: "five_hour".into(),
                utilization: Some(0.2),
                reset_at: Some(now + 3_600_000),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: wake_turn_at,
            }],
            None,
        )
        .unwrap();
    parts
        .clock_cell
        .store(wake_probe_at, std::sync::atomic::Ordering::SeqCst);
    // The tick finds the turn's entry due and probes it through the relay, and the seed goes on once the probe's
    // answer settled the recipe and its row landed, so each capture reads both. The waits read the engine and the
    // ledger, since no admin route is asked while the clock stands back.
    parts.keepalive.step().await;
    fake_upstream::wait_for(Duration::from_secs(5), || {
        let recipes = serde_json::to_value(parts.keepalive.recipes()).unwrap();
        let settled = recipes
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["session_id"] == "s9-wake" && r["cause"] != "probing");
        let landed = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM requests WHERE session_id = 's9-wake' AND kind = 'probe'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        (settled && landed == 1).then_some(())
    })
    .await;
    parts
        .clock_cell
        .store(now, std::sync::atomic::Ordering::SeqCst);
    // A reload at the capture's instant drops the session's pin, unused past the pool's TTL, ahead of the writes below.
    parts.router.reload().await.unwrap();
    events_landed(&parts, "pin_expired", "session_id", "s9-wake", 1).await;
    let response = post(app, "/admin/keys/wall/revoke", "", Some(&cookie)).await;
    assert!(response.status().is_success(), "the key wall is revoked");
    mirror_caught_up(&parts, baseline).await;
    // A refresh of `worn-plan` that failed, settled as the token manager settles one, then its overage.
    let opened = parts
        .store
        .read_for_refresh("worn-plan", true, |_| true, |_| true)
        .map_err(|failure| failure.error)
        .unwrap()
        .expect("worn-plan stands");
    let phoebis_store::RefreshAttempt::Opened(attempt_id) = opened.attempt else {
        panic!("the refresh of worn-plan opens an attempt");
    };
    parts
        .store
        .resolve_refresh_attempt(
            attempt_id,
            worn.incarnation,
            AttemptOutcome::Failed {
                cause: "503".into(),
                detail: "refresh rejected with status 503".into(),
            },
        )
        .unwrap();
    events_landed(&parts, "refresh_failed", "account_id", "worn-plan", 1).await;
    parts
        .router
        .report(phoebis_routing::Report::Overage {
            account_id: "worn-plan".into(),
            evidence: phoebis_routing::OverageEvidence {
                in_use: true,
                since: Some(now - 600_000),
                reset: Some(now + 3_600_000),
                observed_at: now - 60_000,
                source: phoebis_routing::EvidenceSource::Head,
                incarnation: worn.incarnation,
            },
            incarnation: worn.incarnation,
        })
        .await;
    events_landed(&parts, "overage_started", "account_id", "worn-plan", 1).await;
    // The upstream's refusal of `zero-balance`'s credit balance, reported as the relay reports the mark of that answer
    // on an API-key account, with the upstream's words, so the router marks the account's funding retry.
    let unfunded = parts
        .router
        .snapshot()
        .account("zero-balance")
        .expect("the zero-balance account is in the snapshot")
        .clone();
    parts
        .router
        .report(phoebis_routing::Report::AccountState {
            account_id: "zero-balance".into(),
            state: AccountState::FundingRequired,
            generations: phoebis_routing::Generations {
                incarnation: unfunded.incarnation,
                lifecycle: unfunded.lifecycle_generation,
                credential: parts
                    .router
                    .snapshot()
                    .credential_generation("zero-balance")
                    .expect("the zero-balance account holds a secret"),
            },
            cause: StateCause::FundingRefused,
            detail: Some("Your credit balance is too low".into()),
            dispatched_ordinal: None,
        })
        .await;
    events_landed(
        &parts,
        "account_state_changed",
        "account_id",
        "zero-balance",
        1,
    )
    .await;
    // The router sends the state's event ahead of the reload that publishes it, so the selections below, which name
    // the revision of the snapshot read behind this wait, would otherwise race that reload's swap.
    fake_upstream::wait_for(Duration::from_secs(5), || {
        let snapshot = parts.router.snapshot();
        let state = snapshot.account("zero-balance").map(|a| a.state);
        (state == Some(AccountState::FundingRequired)).then_some(())
    })
    .await;
    mirror_caught_up(&parts, baseline).await;
    // A real selection through the router, so `sessions.json` captures a pinned row and the trace below is the
    // shape `select` actually serializes, not a hand-built stand-in.
    let snapshot = parts.router.snapshot();
    let key_row = snapshot
        .key("desktop")
        .expect("the desktop key is in the snapshot")
        .clone();
    let candidates =
        phoebis_routing::resolve(&snapshot, &key_row, "claude-sonnet-5", "claude-sonnet-5")
            .expect("the pool's model rules allow claude-sonnet-5");
    let selected = parts
        .router
        .select(phoebis_routing::SelectRequest {
            request_id: "r-1".into(),
            attempt: 1,
            seq: 1,
            key_id: "desktop".into(),
            key_generation,
            agent_id: "main".into(),
            session_id: "s-fixture".into(),
            canonical_model: "claude-sonnet-5".into(),
            folded_model: "claude-sonnet-5".into(),
            candidates,
            portability: phoebis_routing::Portability::Portable,
            bind_cause: None,
            credit_account: None,
            attempted: Vec::new(),
            now,
            received_at: now,
            fallback_ms: 60_000,
            revision: snapshot.revision,
            probe: None,
            count: false,
            request_class: None,
            context_compacted: false,
            boundaries: Arc::from([]),
            client: ClientClass::ClaudeCode,
            entrypoint: None,
            static_boundaries: Arc::from([]),
            marker: false,
            parent_agent_id: None,
            failed_over: None,
            pin_ended: false,
            keepalive_stopped: false,
            holds: Vec::new(),
            dialed: false,
            held_out: false,
            lane: lane_key("claude-sonnet-5", "standard", "none", "-"),
            fast: false,
            classifier: false,
            body_tokens: 0,
            effort: None,
        })
        .await
        .unwrap();
    let selection = match &selected.result {
        phoebis_routing::SelectResult::Selected(selection) => selection.clone(),
        other => panic!("the pool's two eligible members answer a selection, not {other:?}"),
    };
    let trace_json = serde_json::to_string(&selection.trace).unwrap();
    // The selection's request, ledgered on the account it named, so the pinned row of `s-fixture` carries its client's
    // user agent and one priced request.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            ..request(
                key_generation,
                "r-1",
                now,
                "desktop",
                "s-fixture",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            account_kind: selection.account.kind,
            // The first row of the request list, so the captured list carries a dropped-blocks key.
            input_transformations: serde_json::from_value(j!({
                "thinking_dropped.prefix_binding_mismatch": { "blocks": 2, "first_message": 1 }
            }))
            .unwrap(),
            // A later turn of the session whose read of 500 falls under half the previous request's prompt, past its
            // entry's lifetime and of an agent the keepalive still held, so the captured list carries the size with the
            // two facts and the day's figures count one expiry between turns.
            previous_input_tokens: Some(4_000),
            entry_expired: Some(true),
            agent_released: Some(false),
            ..attempt("r-1", 1, &selection.account.id, 200, "succeeded", now)
        }],
        bodies: None,
    });
    // The failover request's first attempt lands where its messages' prefix is warm, after one hold on its
    // cohort's account, so `request.json` captures a placement and a hold as `select` serializes them on the
    // attempt the shape check reads. The boundaries stand for the conversation `s1` forked from.
    let boundaries: Vec<String> = vec!["b-fixture-1".into(), "b-fixture-2".into()];
    parts
        .router
        .report(phoebis_routing::Report::Affinity(
            phoebis_routing::AffinityReport {
                account_id: "direct".into(),
                incarnation: snapshot
                    .account("direct")
                    .expect("the direct account is in the snapshot")
                    .incarnation,
                key_id: "desktop".into(),
                key_generation,
                canonical_model: "claude-sonnet-5-5".into(),
                lane: lane_key("claude-sonnet-5-5", "standard", "none", "-"),
                root: "s0".into(),
                static_boundaries: Arc::from([]),
                message_boundaries: Arc::from(boundaries.clone()),
                static_sizes: Vec::new(),
                static_hold_ttls: Vec::new(),
                static_ttl_ms: None,
                message_ttl_ms: Some(300_000),
                cache_touched: true,
                prefix_tokens: 500,
                now,
                cache_write_5m_tokens: None,
                cache_write_1h_tokens: None,
                uniform_ttl_ms: None,
                request_id: "r-0".into(),
                seq: 1,
                attempt: 1,
                message_id: None,
            },
        ))
        .await;
    let placed = parts
        .router
        .select(phoebis_routing::SelectRequest {
            request_id: "r-2".into(),
            attempt: 1,
            seq: 2,
            key_id: "desktop".into(),
            key_generation,
            agent_id: "main".into(),
            session_id: "s-fixture-2".into(),
            canonical_model: "claude-sonnet-5-5".into(),
            folded_model: "claude-sonnet-5-5".into(),
            candidates: phoebis_routing::resolve(
                &snapshot,
                &key_row,
                "claude-sonnet-5-5",
                "claude-sonnet-5-5",
            )
            .expect("the pool's model rules allow claude-sonnet-5-5"),
            portability: phoebis_routing::Portability::Portable,
            bind_cause: None,
            credit_account: None,
            attempted: Vec::new(),
            now,
            received_at: now,
            fallback_ms: 60_000,
            revision: snapshot.revision,
            probe: None,
            count: false,
            request_class: None,
            context_compacted: false,
            boundaries: Arc::from([boundaries.as_slice(), &["b-fixture-3".to_string()]].concat()),
            client: ClientClass::ClaudeCode,
            entrypoint: None,
            static_boundaries: Arc::from([]),
            marker: false,
            parent_agent_id: None,
            failed_over: None,
            pin_ended: false,
            keepalive_stopped: false,
            holds: vec![phoebis_routing::HoldFacts {
                account_id: "direct".into(),
                cohort: Some("direct".into()),
                held_ms: 1_250,
                attempt: 1,
                seq: 1,
                ran_out: false,
                reason: HoldReason::Cap,
                until: None,
                waits_for: None,
                pin_ended: false,
                keepalive_stopped: false,
            }],
            dialed: false,
            held_out: false,
            lane: lane_key("claude-sonnet-5-5", "standard", "none", "-"),
            fast: false,
            classifier: false,
            body_tokens: 0,
            effort: None,
        })
        .await
        .unwrap();
    // The request row carries the same summary as the attempt's trace, as the relay writes it on completion.
    let (placed_json, placed_held) = match &placed.result {
        phoebis_routing::SelectResult::Selected(selection) => {
            assert!(
                selection.trace.placement.is_some() && selection.trace.cohort_hold.is_some(),
                "the warm prefix places the request and the hold is on its trace, not {:?}",
                selection.trace
            );
            (
                serde_json::to_string(&selection.trace).unwrap(),
                serde_json::to_string(&selection.trace.cohort_hold).unwrap(),
            )
        }
        other => panic!("the warm prefix's account answers a selection, not {other:?}"),
    };
    // Its in-flight slot goes back now, so no later capture reads the account as busy.
    drop(placed);
    let bucket = phoebis_ledger::bucket_of(now - 60_000);
    parts
        .db
        .insert_samples(
            &[
                // Both samplers spell a window by the usage endpoint's key; the fixture carries one sample of each
                // source, and a weekly window no family row names, which the console keeps under its own key.
                QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "five_hour".into(),
                    utilization: Some(0.62),
                    reset_at: Some(now + 3_600_000),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: bucket * 1_000,
                },
                QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "seven_day".into(),
                    utilization: Some(0.41),
                    reset_at: Some(now + 86_400_000),
                    source: phoebis_ledger::SampleSource::Head,
                    observed_at: bucket * 1_000,
                },
                QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "seven_day_fable".into(),
                    utilization: Some(0.12),
                    reset_at: Some(now + 86_400_000),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: bucket * 1_000,
                },
                QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "seven_day_opus".into(),
                    utilization: Some(0.03),
                    reset_at: Some(now + 86_400_000),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: bucket * 1_000,
                },
            ],
            Some(&ExtraUsageSampleRecord {
                account_id: "business".into(),
                bucket,
                is_enabled: true,
                in_use: Some(false),
                monthly_limit: Some(5_000),
                used_credits: Some(1_234),
                utilization: Some(0.25),
                currency: Some("USD".into()),
                disabled_reason: None,
                overage_reset: None,
                source: phoebis_ledger::SampleSource::Poll,
                spend_limit_minor: None,
                spend_used_minor: None,
                spend_percent: None,
                spend_currency: None,
                spend_exponent: None,
            }),
        )
        .unwrap();
    // The seat's poll with its body's `spend` object, then a head in a later bucket that moves the share and names the
    // reset, so the account row draws its spend window from both.
    for extra in [
        ExtraUsageSampleRecord {
            account_id: "usage-seat".into(),
            bucket: phoebis_ledger::bucket_of(now - 600_000),
            is_enabled: true,
            in_use: None,
            monthly_limit: Some(250_000),
            used_credits: Some(102_500),
            utilization: Some(0.41),
            currency: Some("USD".into()),
            disabled_reason: None,
            overage_reset: None,
            source: phoebis_ledger::SampleSource::Poll,
            spend_limit_minor: Some(250_000),
            spend_used_minor: Some(102_500),
            spend_percent: Some(41.0),
            spend_currency: Some("USD".into()),
            spend_exponent: Some(2),
        },
        ExtraUsageSampleRecord {
            account_id: "usage-seat".into(),
            bucket,
            is_enabled: true,
            in_use: None,
            monthly_limit: None,
            used_credits: None,
            utilization: Some(0.4),
            currency: None,
            disabled_reason: None,
            overage_reset: Some(common::month_end()),
            source: phoebis_ledger::SampleSource::Head,
            spend_limit_minor: None,
            spend_used_minor: None,
            spend_percent: None,
            spend_currency: None,
            spend_exponent: None,
        },
    ] {
        parts.db.insert_samples(&[], Some(&extra)).unwrap();
    }
    // A poll of `business` two days back that read its extra usage off, with the overage's reset, so the quota capture
    // carries both members. It is older than the sample of the last day that the account rows read, so they keep
    // theirs.
    parts
        .db
        .insert_samples(
            &[],
            Some(&ExtraUsageSampleRecord {
                account_id: "business".into(),
                bucket: phoebis_ledger::bucket_of(now - 2 * 86_400_000),
                is_enabled: false,
                in_use: Some(false),
                monthly_limit: Some(5_000),
                used_credits: Some(5_000),
                utilization: Some(1.0),
                currency: Some("USD".into()),
                disabled_reason: Some("out_of_credits".into()),
                overage_reset: Some(common::month_end()),
                source: phoebis_ledger::SampleSource::Poll,
                spend_limit_minor: None,
                spend_used_minor: None,
                spend_percent: None,
                spend_currency: None,
                spend_exponent: None,
            }),
        )
        .unwrap();
    let hour_ago = now - 3_600_000;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            attempts: 2,
            agent_type: Some("Explore".into()),
            compaction: None,
            context_compacted: Some("auto".into()),
            prev_tool_ms: Some(1_235),
            turn_origin: Some("human".into()),
            forked_from: Some("s0".into()),
            fork_depth: Some(2),
            auto_mode: Some("server".into()),
            held: Some(placed_held),
            diagnostics_source: Some("router".into()),
            // An observing guardrail matched and let the request through, so the row carries a match and no block.
            guardrails: vec![GuardrailMatchRecord {
                guardrail_id: "subagent-status-summary".into(),
                position: 0,
                blocked: false,
            }],
            // The serving attempt started 400 ms in, so the head and the first content follow its write.
            ttfb_ms: Some(400 + 120),
            ttfc_ms: Some(400 + 300),
            ..request(
                key_generation,
                "r-failover",
                hour_ago,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![
            AttemptRecord {
                account_kind: AccountKind::ApiKey,
                cooldown_scope: Some("account".into()),
                cooldown_until: Some(now + 1_800_000),
                selection: Some(placed_json),
                stop_reason: None,
                ..attempt("r-failover", 1, "direct", 429, "rate_limited", hour_ago)
            },
            // The router's member named no message on the account the failover reached, and the answer drew no reason.
            AttemptRecord {
                selection: Some(trace_json.clone()),
                stop_reason: Some("tool_use".into()),
                speed: Some("fast".into()),
                cache_miss_reason: Some("not_returned".into()),
                ..attempt(
                    "r-failover",
                    2,
                    "business",
                    200,
                    "succeeded",
                    hour_ago + 400,
                )
            },
        ],
        bodies: None,
    });
    // The mirror writes the pin rows of the two selections above on its own task. Waiting for the second keeps both ids
    // ahead of the events written by hand below on every capture.
    events_landed(&parts, "pin_created", "session_id", "s-fixture-2", 1).await;
    // The session moved during this request's window, so the detail route lists the event beside it and the
    // decoder has a real one to read.
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 100,
        kind: "pin_migrated".into(),
        account_id: Some("business".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-sonnet-5".into()),
        actor: None,
        detail: Some(
            j!({ "agent_id": "main", "from_account": "direct", "epoch": 2, "reason": "spent" })
                .to_string(),
        ),
        pool_id: Some("main".into()),
        agent_id: Some("main".into()),
        request_id: None,
        from_account_id: Some("direct".into()),
    }));
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 200,
        kind: "pin_expired".into(),
        account_id: Some("business".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-sonnet-5".into()),
        actor: None,
        detail: Some(j!({ "agent_id": "main", "reasons": ["cooldown", "spent"] }).to_string()),
        pool_id: Some("main".into()),
        agent_id: Some("main".into()),
        request_id: None,
        from_account_id: None,
    }));
    // The pool's model_rules excludes claude-haiku-*, and the account this cools is one of its members, so the
    // key-models fixture reads the pool's deny entry with no cooldown while a cooldown its pattern matches is live.
    parts
        .router
        .report(phoebis_routing::Report::Cooldown {
            account_id: "business".into(),
            row: phoebis_store::CooldownRow {
                account_id: "business".into(),
                scope: CooldownScope::Model("claude-haiku-4-5-20251001".into()),
                until: now + 1_800_000,
                set_at: 0,
                reason: phoebis_routing::MODEL_REJECTED_REASON.into(),
                window: "model_rejection".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            generations: phoebis_routing::Generations {
                incarnation: 1,
                lifecycle: 1,
                credential: 1,
            },
        })
        .await;
    // An answer to a fast request carried the fast lane's two buckets, so the account rows show the pair.
    let fast_reading = |utilization: f64| phoebis_routing::WindowReading {
        utilization,
        reset: Some(now + 30_000),
        observed_at: now - 5_000,
        source: phoebis_routing::WindowSource::Head,
        plan: None,
        tier: None,
    };
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "business".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: now - 5_000,
                ..Default::default()
            }
            .with(phoebis_relay::FAST_INPUT, fast_reading(0.42))
            .with(phoebis_relay::FAST_OUTPUT, fast_reading(0.08)),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    // The router's reading of the Fable week at the ledger sample's figures, which the reservation reads on the pool's
    // member row and on a Pace pick. The account rows read this window from the router too, at the same 12%.
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "business".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: now - 100_000,
                ..Default::default()
            }
            .with(
                phoebis_routing::SEVEN_DAY_FABLE,
                phoebis_routing::WindowReading {
                    utilization: 0.12,
                    reset: Some(now + 86_400_000),
                    observed_at: now - 100_000,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 300,
        kind: "model_rejected".into(),
        account_id: Some("business".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-haiku-4-5-20251001".into()),
        actor: None,
        detail: Some(j!({ "attempt": 1, "request_id": "req-rejected", "source_request_id": "r-failover", "wire_model": "claude-haiku-4-5" }).to_string()),
        pool_id: Some("main".into()),
        agent_id: None,
        request_id: Some("r-failover".into()),
        from_account_id: None,
    }));
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 350,
        kind: "model_permitted".into(),
        account_id: Some("direct".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-haiku-4-5-20251001".into()),
        actor: None,
        detail: Some(j!({ "attempt": 2, "rejected_by": ["business"], "request_id": "req-permitted", "source_request_id": "r-failover", "wire_model": "claude-haiku-4-5" }).to_string()),
        pool_id: Some("main".into()),
        agent_id: None,
        request_id: Some("r-failover".into()),
        from_account_id: None,
    }));
    // The serving attempt's stream was cut after its head, so the detail answers `stream_cut`. The row sits at the
    // request's finish, where the ledger writes it, so the detail's read of the request's window holds it.
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 900,
        kind: "stream_interrupted".into(),
        account_id: Some("business".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-sonnet-5-5".into()),
        actor: None,
        detail: Some(j!({ "code": "stream_cut", "text": "malformed response: connection closed inside chunked body", "bytes_relayed": 2_048, "upstream_request_id": "req_r-failover_2", "attempt": 2 }).to_string()),
        pool_id: Some("main".into()),
        agent_id: None,
        request_id: Some("r-failover".into()),
        from_account_id: None,
    }));
    // Two weeks of `business`'s 7-day window, one reset the clock walk found, and one Fable week, so the unused
    // allowance capture carries both `observed` words and each reset's pair, the seeded profile's. Days back, so the
    // routing log's hour and the failover's window hold none of them.
    for (window, utilization_before, at, observed) in [
        ("seven_day", 0.62, now - 7 * DAY, "sample"),
        ("seven_day", 0.85, now - 14 * DAY, "clock"),
        ("seven_day_fable", 0.4, now - 10 * DAY, "sample"),
    ] {
        parts.ledger.record(Record::Event(EventRecord {
            at,
            kind: "window_reset".into(),
            account_id: Some("business".into()),
            detail: Some(j!({ "window": window, "utilization_before": utilization_before, "plan": "max_20x", "tier": "default_claude_max_20x", "reset_at": at, "next_reset": at + 7 * DAY, "observed": observed }).to_string()),
            ..Default::default()
        }));
    }
    // The free organization's last reading of the week its term end cut short.
    let free_read_at = free_end - 3 * DAY;
    parts
        .db
        .insert_samples(
            &[QuotaSampleRecord {
                account_id: "free-org".into(),
                bucket: phoebis_ledger::bucket_of(free_read_at),
                window: "seven_day".into(),
                utilization: Some(0.3),
                reset_at: Some(free_end + 4 * DAY),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: free_read_at,
            }],
            None,
        )
        .unwrap();
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            bodies_captured: true,
            diagnostics_source: Some("client".into()),
            // The captured body below holds no cache breakpoint, so the request could read no cache.
            cache_marker: Some(false),
            ..request(
                key_generation,
                "r-captured",
                now - 60_000,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        // Pending beside the other rows' `none`, so the capture carries both words the relay reads from the member.
        // With no breakpoint the answer read and wrote no cache.
        attempts: vec![AttemptRecord {
            cache_miss_reason: Some("pending".into()),
            cache_read_tokens: Some(0),
            cache_write_5m_tokens: Some(0),
            ..attempt("r-captured", 1, "business", 200, "succeeded", now - 60_000)
        }],
        bodies: Some(BodyRecord {
            request_id: "r-captured".into(),
            request_body: br#"{"model":"claude-sonnet-5","messages":[]}"#.to_vec(),
            response_body: Some(br#"{"id":"msg","content":[]}"#.to_vec()),
            request_len_seen: br#"{"model":"claude-sonnet-5","messages":[]}"#.len() as u64,
            response_len_seen: br#"{"id":"msg","content":[]}"#.len() as u64,
            expires_at: now + 86_400_000,
        }),
    });
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            client_drift: Some("hash".into()),
            ..request(
                key_generation,
                "r-failed",
                now - 120_000,
                "desktop",
                "s2",
                502,
                "failed",
            )
        },
        attempts: vec![attempt(
            "r-failed",
            1,
            "business",
            502,
            "upstream_error",
            now - 120_000,
        )],
        bodies: None,
    });
    // A committed stream whose body ended before its `message_stop`, so the requests route answers the sixth
    // outcome and the analytics groups count it in their own column.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            error_code: Some("stream_incomplete".into()),
            ..request(
                key_generation,
                "r-incomplete",
                hour_ago + 600,
                "desktop",
                "s1",
                200,
                "incomplete",
            )
        },
        // The answer read 9,000 of its 9,100 prompt tokens back from the cache, past the hit share, so it counts as a
        // hit under its reason.
        attempts: vec![AttemptRecord {
            input_tokens: Some(100),
            cache_read_tokens: Some(9_000),
            cache_write_5m_tokens: None,
            ..attempt(
                "r-incomplete",
                1,
                "business",
                200,
                "upstream_error",
                hour_ago + 600,
            )
        }],
        bodies: None,
    });
    // A row whose serving attempt carries a placement, so the placements route has a rung to answer rather
    // than an empty list. It stays on a model the price table lists, since its API-key upstream spends dollars the
    // spend fixtures read.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            ..request(
                key_generation,
                "r-placed",
                now - 30_000,
                "desktop",
                "s3",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            account_kind: AccountKind::ApiKey,
            selection: Some(
                r#"{"placement":{"rung":"content","depth":2,"prefix_tokens":500}}"#.into(),
            ),
            // The body carried no diagnostics member, so the answer's missing reason is the router's own word.
            cache_miss_reason: Some("not_requested".into()),
            ..attempt("r-placed", 1, "direct", 200, "succeeded", now - 30_000)
        }],
        bodies: None,
    });
    // A row an earlier key under the same id spent, so the key grouping answers the deleted holder beside
    // the live key and the decoder sees the label.
    parts.ledger.record(Record::Request {
        request: request(
            now - 60_000,
            "r-earlier-holder",
            hour_ago + 500,
            "desktop",
            "s0",
            200,
            "succeeded",
        ),
        attempts: vec![attempt(
            "r-earlier-holder",
            1,
            "business",
            200,
            "succeeded",
            hour_ago + 500,
        )],
        bodies: None,
    });
    // An auxiliary request a guardrail refused at admission: no attempt and no captured body, the observing
    // guardrail's match beside the blocking one's. The client received the 403 while no upstream answered. Older
    // than the rows above it, so the list keeps their order, and the helper's session argument is overridden to
    // none below, so the session rows keep their counts.
    let blocked_at = hour_ago - 600;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            session_id: None,
            finished_at: Some(blocked_at + 4),
            attempts: 0,
            request_bytes: Some(48_213),
            ttfb_ms: None,
            ttfc_ms: None,
            duration_ms: Some(4),
            error_code: Some("guardrail_blocked".into()),
            // The seed writes what `finish` would set, since the harness's `record` skips the assembler.
            refused: true,
            request_class: Some("auxiliary".into()),
            stream_end_at: None,
            guardrail_id: Some("large-auxiliary".into()),
            guardrails: vec![
                GuardrailMatchRecord {
                    guardrail_id: "subagent-status-summary".into(),
                    position: 0,
                    blocked: false,
                },
                GuardrailMatchRecord {
                    guardrail_id: "large-auxiliary".into(),
                    position: 1,
                    blocked: true,
                },
            ],
            ..request(
                key_generation,
                "r-blocked",
                blocked_at,
                "desktop",
                "s1",
                403,
                "rejected",
            )
        },
        attempts: Vec::new(),
        bodies: None,
    });
    // The client's own auto-mode classifier call, served on the plan at no window share, and a request refused for
    // its missing class header. The refusal is a row of its own, since the guardrail step answers before the
    // contract and the blocked row stays a guardrail refusal. Both are older than the blocked row, so the list's
    // first rows keep their places, and under s2, so s1's session row keeps its count.
    let classifier_at = blocked_at - 600;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            request_class: Some("auxiliary".into()),
            classifier: Some("client".into()),
            ..request(
                key_generation,
                "r-classifier",
                classifier_at,
                "desktop",
                "s2",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-classifier",
            1,
            "business",
            200,
            "succeeded",
            classifier_at,
        )],
        bodies: None,
    });
    // A classifier call whose committed attempt ran off the account its judged turn ended on, charged as any call and
    // priced from its counts. Between the call above and the refusal below, so the list's first rows keep their
    // places, and in no session, so the session rows keep their counts.
    let classifier_off_at = classifier_at - 300;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            session_id: None,
            request_class: Some("auxiliary".into()),
            classifier: Some("client_off".into()),
            ..request(
                key_generation,
                "r-classifier-off",
                classifier_off_at,
                "desktop",
                "s2",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-classifier-off",
            1,
            "business",
            200,
            "succeeded",
            classifier_off_at,
        )],
        bodies: None,
    });
    let refused_at = blocked_at - 1_200;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            finished_at: Some(refused_at + 3),
            attempts: 0,
            ttfb_ms: None,
            ttfc_ms: None,
            duration_ms: Some(3),
            error_code: Some("client_contract".into()),
            client_contract: Some("class_header".into()),
            // The seed writes what `finish` would set, since the harness's `record` skips the assembler.
            refused: true,
            stream_end_at: None,
            ..request(
                key_generation,
                "r-contract",
                refused_at,
                "desktop",
                "s2",
                403,
                "rejected",
            )
        },
        attempts: Vec::new(),
        bodies: None,
    });
    // A request the usage-based seat served, billed in dollars under the seat's own funding word, so the request rows
    // carry the attempt's class with one true. Older than the list's first rows and in no session, so the list's first
    // rows keep their places and the session rows their counts. The seat has no plan window, so its attempt carries no
    // 5-hour reading.
    let seat_at = refused_at - 600;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            session_id: None,
            ..request(
                key_generation,
                "r-usage-seat",
                seat_at,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            usage_based: true,
            ratelimit_5h_utilization: None,
            ratelimit_5h_reset: None,
            ..attempt("r-usage-seat", 1, "usage-seat", 200, "succeeded", seat_at)
        }],
        bodies: None,
    });
    // Three answers the upstream refused, each served with the stop reason `refusal`, one category twice and another
    // once, so the request rows carry the refused attempts' responses and the refusal count its rows. Older than every
    // other row and in no session, so the list's first rows keep their places and the session rows their counts.
    for (id, at, category) in [
        ("r-refused-1", seat_at - 1_800, "harmful_request"),
        ("r-refused-2", seat_at - 1_200, "harmful_request"),
        ("r-refused-3", seat_at - 600, "restricted_topic"),
    ] {
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                session_id: None,
                ..request(key_generation, id, at, "desktop", "s1", 200, "succeeded")
            },
            attempts: vec![AttemptRecord {
                stop_reason: Some("refusal".into()),
                refusal_category: Some(category.into()),
                ..attempt(id, 1, "business", 200, "succeeded", at)
            }],
            bodies: None,
        });
    }
    // A fourth refusal on a second model, so the refusal count reads two models, its attempt issuing the fallback
    // credit whose digest the next request presents, so the refusal count reads one fallback. The digest is a made-up
    // value in the columns' form, no token's. Both are older than every other row and in no session, as the refusals
    // above are.
    let issued_digest = "3b7e1f9a5c2d8e4b6a0f7c3d9e1b5a8f2c6d0e4a7b9f1c3e5d8a2b6f0c4e7a9d";
    let issued_at = seat_at - 3_000;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            session_id: None,
            ..request(
                key_generation,
                "r-refused-4",
                issued_at,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            stop_reason: Some("refusal".into()),
            refusal_category: Some("harmful_request".into()),
            issued_digest: Some(issued_digest.into()),
            ..attempt("r-refused-4", 1, "business", 200, "succeeded", issued_at)
        }],
        bodies: None,
    });
    let presented_at = issued_at + 600;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            session_id: None,
            fallback_digest: Some(issued_digest.into()),
            ..request(
                key_generation,
                "r-fallback",
                presented_at,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-fallback",
            1,
            "business",
            200,
            "succeeded",
            presented_at,
        )],
        bodies: None,
    });
    // Two requests of the key `wall` on `worn-plan` two days back, out of every figure of the trailing day, so the
    // request rows carry the members no other row gives a value: a subagent's request of `s9-wake` with the client's
    // hints, its body's shape and its answer's facts, served in overage, and an answer refused with a model recommended
    // in its place. They are older than every other row, so the list keeps its rows' places, and the session's agent
    // lines, which read its whole life, carry the subagent's type.
    let shaped_at = now - 2 * DAY;
    // The model cooldown's row above lands on the router's own task, so it is waited for, which keeps it ahead of the
    // budget's crossing below on every capture.
    events_landed(&parts, "cooldown_set", "account_id", "business", 1).await;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            pool_id: Some("wake".into()),
            agent_id: Some("helper-1".into()),
            parent_agent_id: Some("main".into()),
            agent_type: Some("Explore".into()),
            compaction: Some("auto".into()),
            response_bytes: Some(18_204),
            thinking_diagnostics_source: Some("router".into()),
            temperature: Some(0.7),
            requested_speed: Some("fast".into()),
            requested_service_tier: Some("auto".into()),
            ..request(
                wall_generation,
                "r-shaped",
                shaped_at,
                "wall",
                "s9-wake",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            ttfc_ms: Some(300),
            service_tier: Some("standard".into()),
            client_drift: Some("hash".into()),
            overage_in_use: Some(true),
            stop_reason: Some("stop_sequence".into()),
            stop_sequence: Some("\n\nEND".into()),
            served_model: Some("claude-sonnet-5-5-20260901".into()),
            cleared_input_tokens: Some(2_000),
            ..attempt("r-shaped", 1, "worn-plan", 200, "succeeded", shaped_at)
        }],
        bodies: None,
    });
    let refusal_at = shaped_at - 600;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            pool_id: Some("wake".into()),
            session_id: None,
            ..request(
                wall_generation,
                "r-shaped-refusal",
                refusal_at,
                "wall",
                "s9-wake",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            stop_reason: Some("refusal".into()),
            refusal_category: Some("harmful_request".into()),
            refusal_recommended_model: Some("claude-sonnet-5".into()),
            ..attempt(
                "r-shaped-refusal",
                1,
                "worn-plan",
                200,
                "succeeded",
                refusal_at,
            )
        }],
        bodies: None,
    });
    // The overage's dollars reach the member's month, and the ledger dates the crossing by its clock, so the seed waits
    // for the row while the clock stands at the capture's instant.
    fake_upstream::wait_for(Duration::from_secs(5), || {
        parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events WHERE kind = 'budget_reached' AND account_id = 'worn-plan'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
            .eq(&1)
            .then_some(())
    })
    .await;
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 1
        }),
    )
    .await;
    // The companion session's main pin and a pin of each of its two agents, each placed under an effort word, renewed
    // with a prompt and holding one live cache-map entry rooted at the session, so `sessions.json` carries the row's
    // prompt and effort and the lines of main and its agents. Each selection is narrowed to one member, so no two pins
    // share an account and a model, and each entry lands on its selection's decision, so the ledger counts no orphan
    // for it. The pins are placed a minute before the routing log's hour, which holds the routing stories, the seed of
    // `s5-released`, and the pool `runway` with its key and the placements of `s-laptop`.
    let placed_at = hour_ago - 60_000;
    for (agent, model, account, effort, prompt, prefix_tokens) in [
        (
            "main",
            "claude-sonnet-5-5",
            "business",
            "high",
            52_000,
            41_000,
        ),
        (
            "worker-1",
            "claude-sonnet-5",
            "business",
            "low",
            31_000,
            24_000,
        ),
        (
            "worker-2",
            "claude-sonnet-5-5",
            "direct",
            "low",
            18_500,
            12_000,
        ),
    ] {
        let request_id = format!("r-s1-{agent}");
        let candidates = phoebis_routing::resolve(&snapshot, &key_row, model, model)
            .expect("the pool's model rules allow the model")
            .into_iter()
            .filter(|c| c.account_id == account)
            .collect();
        let answer = parts
            .router
            .select(phoebis_routing::SelectRequest {
                request_id: request_id.clone(),
                attempt: 1,
                seq: 1,
                key_id: "desktop".into(),
                key_generation,
                agent_id: agent.into(),
                session_id: "s1".into(),
                canonical_model: model.into(),
                folded_model: model.into(),
                candidates,
                portability: phoebis_routing::Portability::Portable,
                bind_cause: None,
                credit_account: None,
                attempted: Vec::new(),
                now: placed_at,
                received_at: placed_at,
                fallback_ms: 60_000,
                revision: snapshot.revision,
                probe: None,
                count: false,
                request_class: None,
                context_compacted: false,
                boundaries: Arc::from([]),
                client: ClientClass::ClaudeCode,
                entrypoint: None,
                static_boundaries: Arc::from([]),
                marker: false,
                parent_agent_id: (agent != "main").then(|| "main".into()),
                failed_over: None,
                pin_ended: false,
                keepalive_stopped: false,
                holds: Vec::new(),
                dialed: false,
                held_out: false,
                lane: lane_key(model, "standard", "none", "-"),
                fast: false,
                classifier: false,
                body_tokens: 0,
                effort: Some(effort.into()),
            })
            .await
            .unwrap();
        let selection = match &answer.result {
            phoebis_routing::SelectResult::Selected(selection) => selection.clone(),
            other => panic!("{agent}'s one member answers a selection, not {other:?}"),
        };
        // Its in-flight slot goes back now, so no later capture reads the account as busy.
        drop(answer);
        // Each agent's turn ledgered as a subagent's request on its pin's account, so the companion row's spend, day
        // and agents carry them. Received after main's first answer stopped for a tool, since the session's fork is
        // read off its first request that is not auxiliary, and a subagent's names no fork.
        if agent != "main" {
            let turn_id = format!("r-{agent}");
            let turn_at = hour_ago + 1_000;
            parts.ledger.record(Record::Request {
                request: RequestRecord {
                    agent_id: Some(agent.into()),
                    model: model.into(),
                    canonical_model: model.into(),
                    request_class: Some("subagent".into()),
                    ..request(
                        key_generation,
                        &turn_id,
                        turn_at,
                        "desktop",
                        "s1",
                        200,
                        "succeeded",
                    )
                },
                attempts: vec![AttemptRecord {
                    account_kind: selection.account.kind,
                    ..attempt(&turn_id, 1, account, 200, "succeeded", turn_at)
                }],
                bodies: None,
            });
        }
        parts
            .router
            .report(phoebis_routing::Report::PinRenewed {
                pin: selection.pin.expect("a session's selection holds a pin"),
                now,
                usage: Some(phoebis_routing::PinUsage {
                    input: prompt,
                    ..phoebis_routing::PinUsage::default()
                }),
                keepalive: false,
                cache_ttl_ms: 300_000,
                fast: false,
                turn_end: phoebis_routing::RenewalEnd::Turn,
                thinking_tokens: None,
                input_transformations: None,
            })
            .await;
        parts
            .router
            .report(phoebis_routing::Report::Affinity(
                phoebis_routing::AffinityReport {
                    account_id: account.into(),
                    incarnation: selection.account.incarnation,
                    key_id: "desktop".into(),
                    key_generation,
                    canonical_model: model.into(),
                    lane: lane_key(model, "standard", "none", "-"),
                    root: "s1".into(),
                    static_boundaries: Arc::from([]),
                    message_boundaries: Arc::from([format!("b-s1-{agent}")]),
                    static_sizes: Vec::new(),
                    static_hold_ttls: Vec::new(),
                    static_ttl_ms: None,
                    message_ttl_ms: Some(300_000),
                    cache_touched: true,
                    prefix_tokens,
                    now,
                    cache_write_5m_tokens: None,
                    cache_write_1h_tokens: None,
                    uniform_ttl_ms: None,
                    request_id,
                    seq: 1,
                    attempt: 1,
                    message_id: None,
                },
            ))
            .await;
    }
    // A probe of main on its pin's account, a day and an hour back, so the companion row's spend carries its probes
    // apart while the keepalive overview's day holds no probe row.
    let probe_at = now - DAY - 3_600_000;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            kind: "probe".into(),
            origin: "keepalive".into(),
            ..request(
                key_generation,
                "r-s1-probe",
                probe_at,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-s1-probe",
            1,
            "business",
            200,
            "succeeded",
            probe_at,
        )],
        bodies: None,
    });
    // One auxiliary request of main on a second model, naming no effort, so `sessions.json` reads the row from main's
    // conversation pin beside a pin only auxiliary requests have used, which draws no line. It is placed at the pins'
    // instant, before the routing log's hour, and renewed at its answer's end as theirs are, inside the pool's TTL.
    let auxiliary = parts
        .router
        .select(phoebis_routing::SelectRequest {
            now: placed_at,
            received_at: placed_at,
            request_class: Some("auxiliary".into()),
            ..asked(&parts, key_generation, "r-s1-auxiliary", 1, Some("s1"))
        })
        .await
        .unwrap();
    let selection = match &auxiliary.result {
        phoebis_routing::SelectResult::Selected(selection) => selection.clone(),
        other => panic!("the auxiliary request is placed, not {other:?}"),
    };
    drop(auxiliary);
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: selection.pin.expect("a session's selection holds a pin"),
            now,
            usage: None,
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    // A session no companion reports, placed on `direct` a day and an hour back and failed over to `business` a second
    // later, as the relay's report of a rate limit on its pin's account leaves it, so `sessions.json` carries a stamped
    // pin written later than its agent's first placement. The router's clock stands at the cooldown report's instant
    // and the cooldown ends 30 seconds in, so the move and the cooldown's rows land outside the day the analytics read
    // and before the routing log's hour, and no account answer carries the cooldown. The landed pin's renewal runs with
    // the clock past the cooldown's end and carries the capture's instant. Its id sorts after `s-fixture`, which stays
    // the list's first row.
    let moved_at = now - DAY - 3_600_000;
    let sonnet_on = |account: &str| -> Vec<_> {
        phoebis_routing::resolve(&snapshot, &key_row, "claude-sonnet-5", "claude-sonnet-5")
            .expect("the pool's model rules allow claude-sonnet-5")
            .into_iter()
            .filter(|c| c.account_id == account)
            .collect()
    };
    let source = parts
        .router
        .select(phoebis_routing::SelectRequest {
            candidates: sonnet_on("direct"),
            now: moved_at,
            received_at: moved_at,
            ..asked(&parts, key_generation, "r-moved", 1, Some("s-moved"))
        })
        .await
        .unwrap();
    let source_pin = match &source.result {
        phoebis_routing::SelectResult::Selected(selection) => selection.pin.clone(),
        other => panic!("the moved session's one member answers a selection, not {other:?}"),
    };
    drop(source);
    let direct = snapshot
        .account("direct")
        .expect("the direct account is in the snapshot");
    parts
        .clock_cell
        .store(moved_at + 500, std::sync::atomic::Ordering::SeqCst);
    parts
        .router
        .report(phoebis_routing::Report::Cooldown {
            account_id: "direct".into(),
            row: phoebis_store::CooldownRow {
                account_id: "direct".into(),
                scope: CooldownScope::Account,
                until: moved_at + 30_000,
                set_at: 0,
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: Some("r-moved".into()),
                incarnation: direct.incarnation,
                spend_share: None,
            },
            refused_share: None,
            pin: source_pin,
            generations: phoebis_routing::Generations {
                incarnation: direct.incarnation,
                lifecycle: direct.lifecycle_generation,
                credential: snapshot.credential_generation("direct").unwrap_or(1),
            },
        })
        .await;
    let landing = parts
        .router
        .select(phoebis_routing::SelectRequest {
            attempt: 2,
            candidates: sonnet_on("business"),
            attempted: vec!["direct".into()],
            now: moved_at + 1_000,
            received_at: moved_at,
            ..asked(&parts, key_generation, "r-moved", 2, Some("s-moved"))
        })
        .await
        .unwrap();
    let landed_pin = match &landing.result {
        phoebis_routing::SelectResult::Selected(selection) => {
            assert_eq!(
                (selection.account.id.as_str(), selection.trace.moved),
                ("business", Some("cooldown")),
                "the session's next attempt lands on the sibling as the failover's landing"
            );
            selection.pin.clone()
        }
        other => panic!("the sibling answers the failover's landing, not {other:?}"),
    };
    drop(landing);
    // Past the cooldown's end, a reload's purge drops it on the same clock.
    parts
        .clock_cell
        .store(moved_at + 31_000, std::sync::atomic::Ordering::SeqCst);
    parts.router.reload().await.unwrap();
    // Renewed at the capture's instant before the clock returns there, inside the non-companion timeout: a purge at the
    // capture's clock would find the landed pin unused for longer than the pool's TTL and drop it. The router answers
    // its mailbox in order, so the ask after the report returns once the renewal landed.
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: landed_pin.expect("a session's selection holds a pin"),
            now,
            usage: None,
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    parts.router.pins().await.unwrap();
    parts
        .clock_cell
        .store(now, std::sync::atomic::Ordering::SeqCst);
    // The `cooldown_cleared` row of the reload's purge above lands on the ledger mirror's own task, so it is waited
    // for, which keeps it ahead of the registrations below on every capture.
    events_landed(&parts, "cooldown_cleared", "account_id", "direct", 1).await;
    // The two agents register and each sends one turn, so the keepalive's view carries their recipes and the row lists
    // their lines. Main's later `state` event takes a sequence past theirs.
    for (sequence, agent, model, account) in [
        (2, "worker-1", "claude-sonnet-5", "business"),
        (3, "worker-2", "claude-sonnet-5-5", "direct"),
    ] {
        common::report_as_the_mod(
            &parts.keepalive,
            &key_secret,
            j!({
                "protocol": 1,
                "event": "agent_start",
                "session_id": "s1",
                "instance_id": "i1",
                "sequence": sequence,
                "agent_id": agent
            }),
        )
        .await;
        let request_id = format!("k-{agent}");
        let body = bytes::Bytes::from(format!(
            r#"{{"model":"{model}","max_tokens":10,"messages":[{{"role":"user","content":"hi"}}]}}"#
        ));
        parts
            .keepalive
            .observe(Event::RequestObserved(RequestObserved {
                request_id: request_id.clone(),
                origin: Origin::Client,
                kind: Kind::Inference,
                key_id: Some("desktop".into()),
                key_generation,
                pool_id: Some("main".into()),
                session_id: Some("s1".into()),
                agent_id: Some(agent.into()),
                parent_agent_id: Some("main".into()),
                instance_id: None,
                model: model.into(),
                canonical_model: model.into(),
                wire_model: model.into(),
                stream: false,
                headers: vec![],
                body: body.clone(),
                body_len: body.len() as u64,
                body_capture_hours: 0,
                shape: RequestShape::default(),
                static_hash: None,
                boundaries: Vec::new().into(),
                marked: Vec::new().into(),
                client: phoebis_bus::ClientFacts::default(),
                auto_mode: None,
                fork: phoebis_bus::Fork::default(),
                presented_retired: false,
                rotation_at: None,
                guardrail_id: None,
                guardrails: Vec::new(),
                received_at: now,
                fallback_digest: None,
                cache_marker: false,
            }));
        parts
            .keepalive
            .observe(Event::AccountSelected(AccountSelected {
                request_id: request_id.clone(),
                attempt: 1,
                account_id: account.into(),
                incarnation: parts.store.account(account).unwrap().unwrap().incarnation,
                account_kind: if account == "direct" {
                    "api_key"
                } else {
                    "oauth"
                }
                .into(),
                usage_based: false,
                pin_epoch: Some(1),
                started_at: now,
                cache_ttl_ms: None,
                prev_req: None,
                selection: None,
                previous_input_tokens: None,
                entry_expired: None,
                agent_released: None,
                keepalive_stopped: None,
            }));
        parts
            .keepalive
            .observe(Event::RequestComplete(RequestComplete {
                request_id: request_id.clone(),
                key_id: Some("desktop".into()),
                pool_id: Some("main".into()),
                origin: Origin::Client,
                kind: Kind::Inference,
                attempt: 1,
                account_id: Some(account.into()),
                outcome: phoebis_bus::Outcome::Succeeded,
                status: 200,
                usage: Some(Usage {
                    cache_write_5m_tokens: Some(2_000),
                    ..Default::default()
                }),
                response: ResponseFacts::default(),
                ttfb_ms: None,
                ttfc_ms: None,
                error_code: None,
                client_drift: None,
                client_contract: None,
                client_version: None,
                response_bytes: None,
                response_chunks: None,
                held: None,
                diagnostics: None,
                thinking_diagnostics: None,
                message_id: Some(format!("msg_{request_id}_1")),
                skipped_events: 0,
                interruption: None,
                classifier: None,
                finished_at: now,
            }));
    }
    // The mod releases `worker-2` and starts it again under the record's request generation before its next request,
    // so its recipe and its line read `registered` while its earlier request stays on record, and its pin reads ended
    // until that request. The release names no generation, so it learns the current one from the refusal, as the mod
    // does, and the start takes the one the release answered.
    let released = |request_generation: Option<u64>| {
        let mut body = j!({
            "protocol": 1,
            "event": "state",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 4,
            "agent_id": "worker-2",
            "state": "released"
        });
        if let Some(request_generation) = request_generation {
            body["request_generation"] = request_generation.into();
        }
        body
    };
    let (status, refused) =
        common::report_answer(&parts.keepalive, &key_secret, &released(None)).await;
    assert_ne!(status, 200, "a report under no generation is stale");
    let release = common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        released(refused["request_generation"].as_u64()),
    )
    .await;
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "agent_start",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 5,
            "agent_id": "worker-2",
            "request_generation": release["request_generation"]
        }),
    )
    .await;
    // The companion reports the session's facts and those of `worker-1` ahead of the capture loop, so the captured row
    // carries both sets.
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_facts",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 6,
            "branch": "fix/checkout-retry",
            "cwd": "/home/dev/work/storefront/api",
            "project": "/home/dev/work/storefront",
            "repository": "https://git.example/acme/storefront.git",
            "repository_root": "/home/dev/work/storefront",
            "title": "Checkout retry rework"
        }),
    )
    .await;
    let agent_facts = |request_generation: Option<u64>| {
        let mut body = j!({
            "protocol": 1,
            "event": "agent_facts",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 7,
            "agent_id": "worker-1",
            "agent_type": "code-reviewer",
            "description": "Review the retry loop",
            "name": "reviewer"
        });
        if let Some(request_generation) = request_generation {
            body["request_generation"] = request_generation.into();
        }
        body
    };
    // The report names no generation, so it learns the current one from the refusal, as the mod does.
    let (status, refused) =
        common::report_answer(&parts.keepalive, &key_secret, &agent_facts(None)).await;
    assert_ne!(status, 200, "a report under no generation is stale");
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        agent_facts(refused["request_generation"].as_u64()),
    )
    .await;
    // A session of an instance of its own reports a title and its subagent's name and ends, so `sessions.json` carries
    // a finished session's row with its stored title and its ended agent's stored name.
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s-finished",
            "instance_id": "i-finished",
            "sequence": 1
        }),
    )
    .await;
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_facts",
            "session_id": "s-finished",
            "instance_id": "i-finished",
            "sequence": 2,
            "title": "Ferry timetable import"
        }),
    )
    .await;
    let parser_started = common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "agent_start",
            "session_id": "s-finished",
            "instance_id": "i-finished",
            "sequence": 3,
            "agent_id": "parser-1"
        }),
    )
    .await;
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "agent_facts",
            "session_id": "s-finished",
            "instance_id": "i-finished",
            "sequence": 4,
            "agent_id": "parser-1",
            "request_generation": parser_started["request_generation"],
            "name": "timetable-parser"
        }),
    )
    .await;
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_end",
            "session_id": "s-finished",
            "instance_id": "i-finished",
            "sequence": 5
        }),
    )
    .await;
    // A session whose own option holds the cache warming off sends one request of its main, so `sessions.json` carries
    // the row's cause and state of such a session and the recipes route lists its main's line under the cause.
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s9-quiet",
            "instance_id": "i-quiet",
            "sequence": 1,
            "cache_warming": false
        }),
    )
    .await;
    // Its project is a directory below its repository's root, so its row carries a root apart from the project, where
    // `s1` reports one path for both.
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_facts",
            "session_id": "s9-quiet",
            "instance_id": "i-quiet",
            "sequence": 2,
            "project": "/home/dev/work/harbor/web",
            "repository_root": "/home/dev/work/harbor"
        }),
    )
    .await;
    parts.keepalive.observe(Event::RequestObserved(RequestObserved {
        request_id: "k-quiet".into(),
        origin: Origin::Client,
        kind: Kind::Inference,
        key_id: Some("desktop".into()),
        key_generation,
        pool_id: Some("main".into()),
        session_id: Some("s9-quiet".into()),
        agent_id: Some("main".into()),
        parent_agent_id: None,
        instance_id: None,
        model: "claude-sonnet-5".into(),
        canonical_model: "claude-sonnet-5".into(),
        wire_model: "claude-sonnet-5".into(),
        stream: false,
        headers: vec![],
        body: bytes::Bytes::from(
            r#"{"model":"claude-sonnet-5","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#,
        ),
        body_len: 87,
        body_capture_hours: 0,
        shape: RequestShape::default(),
        static_hash: None,
        boundaries: Vec::new().into(),
        marked: Vec::new().into(),
        client: phoebis_bus::ClientFacts::default(),
        auto_mode: None,
        fork: phoebis_bus::Fork::default(),
        presented_retired: false,
        rotation_at: None,
        guardrail_id: None,
        guardrails: Vec::new(),
        received_at: now,
        fallback_digest: None,
        cache_marker: false,
    }));
    // `s5-released`: a companion session registered nine minutes back on a clock stepped there, whose one subagent took
    // a pin on `business` and was released a minute later, as the mod reports an agent whose work ended. Main holds no
    // pin, so the released agent's pin stands for the row, which reads ended, and the pin placed nine minutes back
    // reads cold. The release is the companion's last report, so the next sweep finds its lease lapsed and the row
    // reads silent since that report. Its id sorts after `s1`, so the pool's pins keep their places, and its pin stands
    // inside the pool's TTL at the capture's instant. The subagent's id is no wider than the `agent` heading of the
    // router's status screen, which renders the captured rows, so that screen's columns keep their widths.
    let released_agent = "c9d4";
    let registered_at = now - 540_000;
    let released_at = now - 480_000;
    parts
        .clock_cell
        .store(registered_at, std::sync::atomic::Ordering::SeqCst);
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s5-released",
            "instance_id": "i-released",
            "sequence": 1
        }),
    )
    .await;
    let subagent_started = common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "agent_start",
            "session_id": "s5-released",
            "instance_id": "i-released",
            "sequence": 2,
            "agent_id": released_agent
        }),
    )
    .await;
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            agent_id: released_agent.into(),
            parent_agent_id: Some("main".into()),
            candidates: sonnet_on("business"),
            now: registered_at,
            received_at: registered_at,
            ..asked(&parts, key_generation, "r-released", 1, Some("s5-released"))
        })
        .await
        .unwrap();
    assert!(
        matches!(&answer.result, phoebis_routing::SelectResult::Selected(_)),
        "the released subagent's one member answers a selection"
    );
    drop(answer);
    parts
        .clock_cell
        .store(released_at, std::sync::atomic::Ordering::SeqCst);
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        j!({
            "protocol": 1,
            "event": "state",
            "session_id": "s5-released",
            "instance_id": "i-released",
            "sequence": 3,
            "agent_id": released_agent,
            "request_generation": subagent_started["request_generation"],
            "state": "released"
        }),
    )
    .await;
    parts
        .clock_cell
        .store(now, std::sync::atomic::Ordering::SeqCst);
    // The route reads the stored sets, so the captured rows read landed ones.
    parts.keepalive.flush_persisted().await;
    parts.keepalive.observe(Event::RequestObserved(RequestObserved { request_id: "k1".into(), origin: Origin::Client, kind: Kind::Inference, key_id: Some("desktop".into()), key_generation, pool_id: Some("main".into()), session_id: Some("s1".into()), agent_id: Some("main".into()), parent_agent_id: None, instance_id: None, model: "claude-sonnet-5".into(), canonical_model: "claude-sonnet-5".into(), wire_model: "claude-sonnet-5".into(), stream: false, headers: vec![], body: bytes::Bytes::from(r#"{"model":"claude-sonnet-5","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}"#), body_len: 87, body_capture_hours: 0, shape: RequestShape::default(), static_hash: None, boundaries: Vec::new().into(), marked: Vec::new().into(), client: phoebis_bus::ClientFacts::default(), auto_mode: None, fork: phoebis_bus::Fork::default(), presented_retired: false, rotation_at: None, guardrail_id: None, guardrails: Vec::new(), received_at: now, fallback_digest: None, cache_marker: false }));
    parts
        .keepalive
        .observe(Event::AccountSelected(AccountSelected {
            request_id: "k1".into(),
            attempt: 1,
            account_id: "direct".into(),
            incarnation: parts.store.account("direct").unwrap().unwrap().incarnation,
            account_kind: "api_key".into(),
            usage_based: false,
            pin_epoch: Some(1),
            started_at: now,
            cache_ttl_ms: None,
            prev_req: None,
            selection: None,
            previous_input_tokens: None,
            entry_expired: None,
            agent_released: None,
            keepalive_stopped: None,
        }));
    parts
        .keepalive
        .observe(Event::RequestComplete(RequestComplete {
            request_id: "k1".into(),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            origin: Origin::Client,
            kind: Kind::Inference,
            attempt: 1,
            account_id: Some("direct".into()),
            outcome: phoebis_bus::Outcome::Succeeded,
            status: 200,
            usage: Some(Usage {
                cache_write_5m_tokens: Some(2_000),
                ..Default::default()
            }),
            response: ResponseFacts::default(),
            ttfb_ms: None,
            ttfc_ms: None,
            error_code: None,
            client_drift: None,
            client_contract: None,
            client_version: None,
            response_bytes: None,
            response_chunks: None,
            held: None,
            diagnostics: None,
            thinking_diagnostics: None,
            message_id: Some("msg_k1_1".into()),
            skipped_events: 0,
            interruption: None,
            classifier: None,
            finished_at: now,
        }));
    let ready = wait_json(app, "/admin/requests", &cookie, |v| {
        v["requests"].as_array().unwrap().len() == 21
    })
    .await;
    hold(&planted, "requests", "GET /admin/requests", ready);
    // A page of five, so the list's page carries the cursor past it.
    let response = get(app, "/admin/requests?limit=5", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "a page of the request log answers");
    hold(
        &planted,
        "requests_page",
        "GET /admin/requests?limit=5",
        json(response).await,
    );
    // A later turn of `worker-1` on a second model, so the companion row's entry for the agent sums its requests over
    // both models and names the newer one's. It lands after the requests capture, so the request list keeps its rows,
    // and after the session's first request, so the session's fork stands.
    let second_model_at = hour_ago + 2_000;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            agent_id: Some("worker-1".into()),
            request_class: Some("subagent".into()),
            ..request(
                key_generation,
                "r-worker-1-second-model",
                second_model_at,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-worker-1-second-model",
            1,
            "business",
            200,
            "succeeded",
            second_model_at,
        )],
        bodies: None,
    });
    // A plan-funded answer on a Fable model, which both shipped tables price, in an hour no other row lands in, so the
    // burn capture carries a point whose Fable week figure, 5-hour figure and plan dollars each read a number. It lands
    // after the requests capture, so the request list keeps its rows, and in no session, so the session rows keep
    // their counts. The ledger lands records in order, so the unweighted row's wait below covers it.
    let fable_at = now - 3 * 3_600_000;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            model: "claude-fable-5-1".into(),
            canonical_model: "claude-fable-5-1".into(),
            session_id: None,
            ..request(
                key_generation,
                "r-fable",
                fable_at,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-fable",
            1,
            "business",
            200,
            "succeeded",
            fable_at,
        )],
        bodies: None,
    });
    // The dashboard while each plan-funded row of the day prices, ahead of the row below that prices nothing, so a
    // capture carries the day's Pro-week figure. The wait reads the Fable row landed, the last one ahead of it.
    fake_upstream::wait_for(Duration::from_secs(5), || {
        parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM requests WHERE id = 'r-fable'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap()
            .eq(&1)
            .then_some(())
    })
    .await;
    let response = get(app, "/admin/dashboard", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "the dashboard answers");
    hold(
        &planted,
        "dashboard_priced",
        "GET /admin/dashboard",
        json(response).await,
    );
    // A plan-funded answer on a model the shipped cost model does not list, so it has no weight, so the attention
    // capture holds the unpriced model's item and the analytics captures a null figure beside priced ones. An unlisted
    // id rather than a listed unweighted one, so a revision that weighs a listed model moves nothing here. It lands
    // after the requests capture and in the newest hour, so the request list keeps its rows and the newest priced burn
    // point still carries cache reads and output.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            model: "claude-opus-99".into(),
            canonical_model: "claude-opus-99".into(),
            session_id: None,
            ..request(
                key_generation,
                "r-unweighted",
                now - 60_000,
                "desktop",
                "s1",
                200,
                "succeeded",
            )
        },
        attempts: vec![attempt(
            "r-unweighted",
            1,
            "business",
            200,
            "succeeded",
            now - 60_000,
        )],
        bodies: None,
    });
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts
            .attention
            .conditions(now)
            .await
            .unwrap()
            .iter()
            .any(|c| c.kind == phoebis_attention::Kind::ModelUnpriced && c.holds)
            .then_some(())
    })
    .await;
    // One exhaustion, so the attention capture carries an item of the shape the console decodes. On the pool whose one
    // member is past its term end, so no read finds a member eligible and the item holds. The completion goes on the
    // bus alone: the ledger's assembler reads the same bus, and an observation ahead of it would land a request row
    // that moves the captured requests.
    parts.bus.publish(Event::RequestComplete(RequestComplete {
        request_id: "x1".into(),
        key_id: Some("desktop".into()),
        pool_id: Some("retired".into()),
        origin: Origin::Client,
        kind: Kind::Inference,
        attempt: 0,
        account_id: None,
        outcome: phoebis_bus::Outcome::Exhausted,
        status: 429,
        usage: None,
        response: ResponseFacts::default(),
        ttfb_ms: None,
        ttfc_ms: None,
        error_code: Some("accounts_exhausted".into()),
        client_drift: None,
        client_contract: None,
        client_version: None,
        response_bytes: None,
        response_chunks: None,
        held: None,
        diagnostics: None,
        thinking_diagnostics: None,
        message_id: None,
        skipped_events: 0,
        interruption: None,
        classifier: None,
        finished_at: now,
    }));
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts
            .attention
            .conditions(now)
            .await
            .unwrap()
            .iter()
            .any(|c| {
                c.kind == phoebis_attention::Kind::PoolExhausted
                    && c.subject.id == "retired"
                    && c.holds
            })
            .then_some(())
    })
    .await;
    // The replay's counts while the parked table is still empty.
    let replayed = post(app, "/admin/ledger/parked/replay", "", Some(&cookie)).await;
    assert_eq!(replayed.status(), 200);
    hold(
        &planted,
        "replay",
        "POST /admin/ledger/parked/replay",
        json(replayed).await,
    );
    // One priced record parked on the harness's pool, so the attention capture carries the parked item beside the
    // exhaustion.
    common::park_unreadable(&parts.db, "main", "business", now);
    // A 5-hour window of `business` that ended two hours ago and charged 1.4 times the table.
    let window_end = now - 2 * 3_600_000;
    // One row of each routing condition, as the ledger's hourly fold writes them, so the attention capture carries the
    // five kinds beside the others, the drift naming the window above.
    let condition = |kind: phoebis_ledger::RoutingKind,
                     subject_kind: &str,
                     subject: &str,
                     pool: Option<&str>,
                     since: i64,
                     detail| {
        phoebis_ledger::RoutingCondition {
            kind,
            subject_kind: subject_kind.into(),
            subject_id: subject.into(),
            pool_id: pool.map(String::from),
            since,
            count: 1,
            detail,
            computed_at: now,
        }
    };
    common::seed_conditions(
        &parts,
        &[
            condition(
                phoebis_ledger::RoutingKind::WallReached,
                "account",
                "business",
                None,
                hour_ago + 40 * 60_000,
                j!({
                    "early_ms": null,
                    "projection_error": 0.04,
                    "setting": ["shed_cap", "five_hour_ceiling"],
                    "walls": 1,
                    "windows": ["five_hour"],
                }),
            ),
            condition(
                phoebis_ledger::RoutingKind::DestinationSpent,
                "account",
                "business",
                None,
                hour_ago + 10 * 60_000,
                j!({
                    "fits": { "rewrite_only": 1 },
                    "moves": 1,
                    "setting": ["five_hour_ceiling"],
                    "windows": ["five_hour"],
                }),
            ),
            condition(
                phoebis_ledger::RoutingKind::ShedNoRunway,
                "pool",
                "main",
                Some("main"),
                hour_ago + 5 * 60_000,
                j!({
                    "accounts": ["business"],
                    "rounds": 1,
                    "setting": ["five_hour_ceiling", "weekly_ceiling"],
                }),
            ),
            condition(
                phoebis_ledger::RoutingKind::MeterDrift,
                "account",
                "business",
                None,
                window_end,
                j!({
                    "effective": phoebis_ledger::CostRevisions::shipped().in_force(now).effective,
                    "source": "shipped",
                    "windows": [{
                        "observed_rise": 0.7,
                        "predicted_share": 0.5,
                        "ratio": 1.4,
                        "requests": 3,
                        "window": "five_hour",
                        "window_end": window_end,
                    }],
                }),
            ),
            phoebis_ledger::RoutingCondition {
                count: 3,
                ..condition(
                    phoebis_ledger::RoutingKind::SlowedLong,
                    "account",
                    "business",
                    Some("main"),
                    now - 6 * 3_600_000,
                    j!({
                        "bar_ms": 3_600_000,
                        "held": 7,
                        "held_ms": 5_400_000,
                        "open": false,
                        "setting": ["slow_down_stretch_seconds"],
                        "spans": 3,
                    }),
                )
            },
        ],
    )
    .await;
    // The window's reconciled row, as the hourly fold writes it, so the reconciliations capture carries a row. It lands
    // after the ledger's fold at start, which would otherwise read it and write the drift row the seeded one above
    // collides with.
    parts
        .db
        .write(|c| {
            c.execute(
                "INSERT INTO window_reconciliations (account_id, window, window_end, first_reading_at, \
                 last_reading_at, observed_rise, predicted_share, ratio, requests, computed_at) \
                 VALUES ('business', 'five_hour', ?1, ?2, ?3, 0.7, 0.5, 1.4, 3, ?4)",
                rusqlite::params![
                    window_end,
                    window_end - 4 * 3_600_000,
                    window_end - 30 * 60_000,
                    now - 3_600_000
                ],
            )?;
            Ok(())
        })
        .unwrap();
    // The GET reads no endpoint of its own, so the capture reads a clean poll's snapshot and standing.
    parts.usage.poll_reporting("business").await.unwrap();
    // The affinity report above stands for an earlier request, `r-0`, whose decision the ledger never stored, so its
    // cache map is the one orphan `system.json` counts. It is waited for, so every capture reads the same figure.
    let stats = parts.ledger.stats();
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (stats
            .cache_map_orphans
            .load(std::sync::atomic::Ordering::Relaxed)
            == 1)
            .then_some(())
    })
    .await;
    // `reset-used`'s one reset was used through the router at the capture's instant, its row recorded as the use
    // route's builder writes it. Recorded after the paired transitions, so it lands after the mirror's rows in every
    // capture, and waited for, so the grant's `used_at` and the `written` figure of `system.json` count it.
    parts.ledger.record(phoebis_ledger::limit_reset_claimed(
        "reset-used",
        parts
            .store
            .account("reset-used")
            .unwrap()
            .expect("the seed inserted `reset-used`")
            .incarnation,
        "admin",
        "rg-used-1",
        &phoebis_oauth::Claim {
            at: now,
            label: "Launch reset".into(),
            outcome: phoebis_oauth::ClaimOutcome::Used,
            reply: phoebis_oauth::ClaimReply::Answered {
                answer: Some(phoebis_oauth::ClaimAnswer {
                    cleared: vec![],
                    cooldown_until: None,
                    reason: None,
                    resets_left: None,
                    result: "reset".into(),
                    weekly_resets_at: None,
                }),
                status: 200,
            },
            request_id: "00000000-0000-4000-8000-0000000000c1".into(),
        },
    ));
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        let claimed = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events WHERE kind = 'limit_reset_claimed'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        (claimed == 1).then_some(())
    })
    .await;
    // `business`'s Fable week fell half an hour ago under its unchanged reset to a figure under the margin, as a reset
    // used outside the router reads, so the routing log holds the kind and the unused allowance capture a `claim` row.
    // Its detail lacks `pair_changed`, as an event stored before the detail named the member does, so the captured
    // `claim` row stands on the read's default and a read that refuses such a detail loses it. Waited for as the claim
    // is, so both captures and the `written` figure of `system.json` count it.
    parts.ledger.record(Record::Event(EventRecord {
        at: now - 1_800_000,
        kind: "window_dropped".into(),
        account_id: Some("business".into()),
        detail: Some(j!({ "window": "seven_day_fable", "utilization_before": 0.58, "utilization": 0.02, "reset": now + DAY, "plan": "max_20x", "tier": "default_claude_max_20x" }).to_string()),
        ..Default::default()
    }));
    // `business`'s 7-day week fell 45 minutes ago under its unchanged reset to a figure under the margin, before the
    // Fable week's drop, since that drop names the pair the account holds today. The event names the pair from before a
    // plan change with `pair_changed` true, and no used claim of the account joins it, so the unused allowance captures
    // a `plan_changed` row and the routing log a detail that holds the member. The wait below counts both drops.
    parts.ledger.record(Record::Event(EventRecord {
        at: now - 2_700_000,
        kind: "window_dropped".into(),
        account_id: Some("business".into()),
        detail: Some(j!({ "window": "seven_day", "utilization_before": 0.64, "utilization": 0.03, "reset": now + DAY, "plan": "max_5x", "tier": "default_claude_max_5x", "pair_changed": true }).to_string()),
        ..Default::default()
    }));
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        let dropped = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM events WHERE kind = 'window_dropped'",
                    [],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        (dropped == 2).then_some(())
    })
    .await;
    // Five limit reset blocks, each read through the service as a poll slot reads one. The five accounts hold the
    // seed's one token, so the fake cannot tell their reads apart and is set to each block in turn. The reads follow
    // the paired transitions, so no row of the routing log and no count of `system.json` waits on them.
    let resets_answer = |block: &Value| fake_upstream::Respond::Json {
        status: 200,
        headers: vec![],
        body: j!({ "cedar_ember": block }).to_string().into_bytes(),
    };
    let business_resets = j!({
        "eligible": true,
        "grants": [
            {
                "clears": ["seven_day_overage_included"],
                "ends_at": "2026-12-01T00:00:00Z",
                "gives_back_weekly": true,
                "id": "rg-business-1",
                "label": "Launch reset",
                "resets_left": 1,
                "resets_total": 1,
                "starts_at": "2026-10-01T00:00:00Z",
                "usable_now": true,
            },
            {
                "clears": ["seven_day_overage_included"],
                "ends_at": "2026-12-01T00:00:00Z",
                "gives_back_weekly": true,
                "id": "rg-business-2",
                "label": "Launch reset",
                "resets_left": 1,
                "resets_total": 1,
                "starts_at": "2026-10-01T00:00:00Z",
                "usable_now": true,
            },
        ],
    });
    for (id, block) in [
        ("business", business_resets.clone()),
        (
            "reset-cooldown",
            j!({
                "cooldown_until": "2026-10-12T12:00:00Z",
                "eligible": true,
                "grants": [{
                    "clears": ["seven_day_overage_included"],
                    "ends_at": "2026-12-01T00:00:00Z",
                    "id": "rg-cooldown-1",
                    "label": "Launch reset",
                    "resets_left": 1,
                    "resets_total": 1,
                    "starts_at": "2026-10-01T00:00:00Z",
                    "unavailable_reason": "cooldown",
                    "usable_now": false,
                }],
            }),
        ),
        (
            "reset-ending",
            j!({
                "eligible": true,
                "grants": [{
                    "clears": ["seven_day_overage_included"],
                    "ends_at": "2026-10-14T00:00:00Z",
                    "id": "rg-ending-1",
                    "label": "Launch reset",
                    "resets_left": 1,
                    "resets_total": 1,
                    "starts_at": "2026-10-01T00:00:00Z",
                    "usable_now": true,
                }],
            }),
        ),
        (
            "reset-used",
            j!({
                "eligible": true,
                "grants": [{
                    "clears": ["seven_day_overage_included"],
                    "ends_at": "2026-12-01T00:00:00Z",
                    "id": "rg-used-1",
                    "label": "Launch reset",
                    "resets_left": 0,
                    "resets_total": 1,
                    "starts_at": "2026-10-01T00:00:00Z",
                    "unavailable_reason": "unavailable",
                    "usable_now": false,
                }],
            }),
        ),
        (
            "usage-seat",
            j!({ "eligible": false, "grants": [], "ineligible_reason": "seat" }),
        ),
    ] {
        parts
            .up
            .set_rule_after(0, common::LIMIT_RESETS_PATH, resets_answer(&block));
        let read = parts.usage.limit_resets(id).await.unwrap();
        assert!(read.is_some(), "{id}: the fake answers its block");
    }
    // A Fable pin of `business` beside its pins of other models, the use that the reservation holds room for and that
    // a reservation's round leaves out. It is placed at the companion's pins' instant, before the routing log's hour,
    // and renewed at the capture's, inside the pool's TTL. Its id sorts after `s-fixture`, which stays the list's first
    // row.
    let fable_model = "claude-fable-5-1";
    let fable = parts
        .router
        .select(phoebis_routing::SelectRequest {
            canonical_model: fable_model.into(),
            folded_model: fable_model.into(),
            candidates: phoebis_routing::resolve(
                &parts.router.snapshot(),
                &key_row,
                fable_model,
                fable_model,
            )
            .expect("the pool's model rules allow the Fable model"),
            now: placed_at,
            received_at: placed_at,
            lane: lane_key(fable_model, "standard", "none", "-"),
            ..asked(&parts, key_generation, "r-reserved", 1, Some("s-reserved"))
        })
        .await
        .unwrap();
    let fable_pin = match &fable.result {
        phoebis_routing::SelectResult::Selected(selection) => {
            assert_eq!(
                selection.account.id, "business",
                "the Fable session lands on the plan account"
            );
            selection.pin.clone()
        }
        other => panic!("the Fable session answers a selection, not {other:?}"),
    };
    drop(fable);
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: fable_pin.expect("a session's selection holds a pin"),
            now,
            usage: None,
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    // The mirror writes the Fable pin's row on its own task. Waiting for it keeps its id ahead of the registry row of
    // the pool's POST below on every capture.
    events_landed(&parts, "pin_created", "session_id", "s-reserved", 1).await;
    // The pool `slowed` with the slow-down on, a stretch of ten minutes and a hold of a minute, over its one member,
    // `slowed-plan`, so the pool fixtures carry the switch on and the account fixtures a slowed account. Its TTL of two
    // hours keeps the account's pin, placed a minute before the routing log's hour, through the capture, and its label
    // sorts after Main's, so `main` stays the list's first pool. Its key `tablet` holds that pin.
    let response = post(app, "/admin/pools", r#"{"id":"slowed","label":"Slowed","strategy":"priority","affinity_ttl_seconds":7200,"slow_down":true,"slow_down_stretch_seconds":600,"slow_down_hold_seconds":60,"five_hour_ceiling":0.95,"burn_average_seconds":1800,"members":[{"account_id":"slowed-plan","priority":0}]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the slowed pool is created");
    let tablet = json(
        post(
            app,
            "/admin/keys",
            r#"{"id":"tablet","label":"Tablet","pool_id":"slowed"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let tablet_secret = tablet["secret"]
        .as_str()
        .expect("a created key answers its secret once")
        .to_string();
    // The pool `runway` over `runway-plan` and `spare-plan` with its 5-hour ceiling named and its weekly ceiling at 0.9,
    // which `spare-plan`'s 7-day reading below stands over, and its key `laptop`, both created fourteen minutes back on
    // a clock stepped there, so the key's generation stands apart from the capture's instant and the pool stands ahead
    // of its key and of the placements in it. The step stays inside the admin session's idle limit of fifteen minutes,
    // so the cookie answers again at the capture's instant. The pool's label sorts after Main's and the key's after
    // Desktop's, so `main` and `desktop` stay their lists' first rows.
    parts
        .clock_cell
        .store(now - 840_000, std::sync::atomic::Ordering::SeqCst);
    let response = post(app, "/admin/pools", r#"{"id":"runway","label":"Runway","strategy":"priority","five_hour_ceiling":0.95,"weekly_ceiling":0.9,"members":[{"account_id":"runway-plan","priority":0},{"account_id":"spare-plan","priority":1}]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the runway pool is created");
    let laptop = json(
        post(
            app,
            "/admin/keys",
            r#"{"id":"laptop","label":"Laptop","pool_id":"runway"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    parts
        .clock_cell
        .store(now, std::sync::atomic::Ordering::SeqCst);
    let laptop_secret = laptop["secret"]
        .as_str()
        .expect("a created key answers its secret once")
        .to_string();
    let planted = crate::planted(
        &[
            access_token,
            refresh_token,
            worn_access_token,
            worn_refresh_token,
        ],
        &[
            &key_secret,
            &wall_secret,
            &wall_rotated_secret,
            &tablet_secret,
            &laptop_secret,
        ],
    );
    let tablet_generation = parts.store.api_key("tablet").unwrap().unwrap().created_at;
    let laptop_generation = parts.store.api_key("laptop").unwrap().unwrap().created_at;
    mirror_caught_up(&parts, baseline).await;
    // The seeds of a marked, a dropped, a bound and a fast pin, the members no other seed gives a value. The four pins
    // sit under `desktop` on `business`, placed 26 hours back on a clock stepped there: outside the trailing day the
    // analytics read, and past the thirty burn averages after which a burn reads zero, so the marked pin's priced burn
    // reads nothing at the capture's instant and no figure of `business` that a story reads moves. The stepped clock
    // keeps each of them inside the pool's TTL for a purge until its last renewal below, and no admin route is asked
    // while it stands, since a session's idle time reads the clock.
    let back = now - 26 * 3_600_000;
    parts
        .clock_cell
        .store(back + 300_000, std::sync::atomic::Ordering::SeqCst);
    let on_business = |model: &str| -> Vec<_> {
        phoebis_routing::resolve(&parts.router.snapshot(), &key_row, model, model)
            .expect("the pool's model rules allow the model")
            .into_iter()
            .filter(|c| c.account_id == "business")
            .collect()
    };
    let pin_of = |answer: &phoebis_routing::SelectAnswer, what: &str| match &answer.result {
        phoebis_routing::SelectResult::Selected(selection) => selection
            .pin
            .clone()
            .expect("a session's selection holds a pin"),
        other => panic!("{what} answers a selection, not {other:?}"),
    };
    // `s-dropped`: a pin of `claude-fable-5` that holds 9,000 tokens of thinking of `business`, so its move to `direct`,
    // whose pair with `business` reads bound on that model, drops them, and the pin fixtures carry the drop's size and
    // cost. Placed ahead of the marked pin, so its fresh placement finds no warm priced pin to book a burn by.
    let dropped_model = "claude-fable-5";
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            canonical_model: dropped_model.into(),
            folded_model: dropped_model.into(),
            candidates: on_business(dropped_model),
            now: back,
            received_at: back,
            lane: lane_key(dropped_model, "standard", "none", "-"),
            ..asked(&parts, key_generation, "r-dropped", 1, Some("s-dropped"))
        })
        .await
        .unwrap();
    let dropped_pin = pin_of(&answer, "the dropped session's one member");
    drop(answer);
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: dropped_pin.clone(),
            now: back + 1_000,
            usage: Some(phoebis_routing::PinUsage {
                input: 46_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: Some(9_000),
            input_transformations: None,
        })
        .await;
    // `s-marked`: a pin of `MARKED_MODEL`, the one pin of `business` the capture's rate prices. Its 18,000 input tokens
    // fold over the pool's 30-minute average to ten a second, ten 5-hour windows an hour, so with the window at 0.62 its
    // projection five hours out reads far over the wall and the round below marks it, and the pin fixtures carry a
    // mark.
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            canonical_model: MARKED_MODEL.into(),
            folded_model: MARKED_MODEL.into(),
            candidates: on_business(MARKED_MODEL),
            now: back + 2_000,
            received_at: back + 2_000,
            lane: lane_key(MARKED_MODEL, "standard", "none", "-"),
            ..asked(&parts, key_generation, "r-marked", 1, Some("s-marked"))
        })
        .await
        .unwrap();
    let marked_pin = pin_of(&answer, "the marked session's one member");
    drop(answer);
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: marked_pin.clone(),
            now: back + 3_000,
            usage: Some(phoebis_routing::PinUsage {
                input: 18_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    // The router's reading of `business`'s 5-hour window at the ledger sample's figures, which the account rows read
    // from the router too. Its reset lies past the capture's instant, so no reset passes before the spent story reads
    // the window again, and its horizon at the turns below lies five hours out.
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "business".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: phoebis_ledger::bucket_of(now - 60_000) * 1_000,
                ..Default::default()
            }
            .with(
                phoebis_routing::FIVE_HOUR,
                phoebis_routing::WindowReading {
                    utilization: 0.62,
                    reset: Some(now + 3_600_000),
                    observed_at: phoebis_ledger::bucket_of(now - 60_000) * 1_000,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    // The next two turns of `s-dropped` run through its pin with every member of the pool a candidate. Each runs the
    // shed rule on `business`: the first stamps the 5-hour window over the wall, and the second, past the wait that a
    // wall minutes out sets, fires the round that marks the window's one priced pin. The pin of the turns holds no
    // priced burn, so the round leaves it where it stands.
    for (request_id, at) in [
        ("r-dropped-2", back + 60_000),
        ("r-dropped-3", back + 240_000),
    ] {
        let answer = parts
            .router
            .select(phoebis_routing::SelectRequest {
                canonical_model: dropped_model.into(),
                folded_model: dropped_model.into(),
                candidates: phoebis_routing::resolve(
                    &parts.router.snapshot(),
                    &key_row,
                    dropped_model,
                    dropped_model,
                )
                .expect("the pool's model rules allow the model"),
                now: at,
                received_at: at,
                lane: lane_key(dropped_model, "standard", "none", "-"),
                request_class: Some("main".into()),
                ..asked(&parts, key_generation, request_id, 1, Some("s-dropped"))
            })
            .await
            .unwrap();
        match &answer.result {
            phoebis_routing::SelectResult::Selected(selection) => assert_eq!(
                selection.account.id, "business",
                "the dropped session's turn stays on its pin's account"
            ),
            other => panic!("the dropped session's turn answers a selection, not {other:?}"),
        }
        drop(answer);
    }
    // `s-bound`: a main turn of `claude-sonnet-5` whose third message names a document by its file id, so its pin reads
    // account-bound with that block as its bind's cause, and its answer's 12,000 input tokens give the pin a size beside
    // the move cost that no round can price for it.
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            candidates: on_business("claude-sonnet-5"),
            portability: phoebis_routing::Portability::Hold,
            bind_cause: Some(document_cause()),
            now: back + 245_000,
            received_at: back + 245_000,
            ..asked(&parts, key_generation, "r-bound", 1, Some("s-bound"))
        })
        .await
        .unwrap();
    let bound_pin = pin_of(&answer, "the bound session's one member");
    drop(answer);
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: bound_pin.clone(),
            now: back + 246_000,
            usage: Some(phoebis_routing::PinUsage {
                input: 12_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    // `s-fast`: a turn of `claude-sonnet-5` on the fast lane, answered fast, so its pin reads fast. A fast request books
    // nothing.
    let fast_lane = lane_key("claude-sonnet-5", "fast", "none", "-");
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            candidates: on_business("claude-sonnet-5"),
            now: back + 250_000,
            received_at: back + 250_000,
            lane: fast_lane,
            fast: true,
            ..asked(&parts, key_generation, "r-fast", 1, Some("s-fast"))
        })
        .await
        .unwrap();
    let fast_pin = pin_of(&answer, "the fast session's one member");
    drop(answer);
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: fast_pin.clone(),
            now: back + 251_000,
            usage: Some(phoebis_routing::PinUsage {
                input: 7_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: true,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    // The four renewed at last inside the pool's TTL and before the capture's instant, a minute apart, with no usage, so
    // no burn folds again, a purge at the capture's clock keeps each pin, and each session sorts behind the rows renewed
    // at the capture's instant.
    for (pin, at) in [
        (marked_pin, now - 240_000),
        (bound_pin, now - 180_000),
        (dropped_pin, now - 120_000),
        (fast_pin, now - 60_000),
    ] {
        parts
            .router
            .report(phoebis_routing::Report::PinRenewed {
                pin,
                now: at,
                usage: None,
                keepalive: false,
                cache_ttl_ms: 300_000,
                fast: false,
                turn_end: phoebis_routing::RenewalEnd::Turn,
                thinking_tokens: None,
                input_transformations: None,
            })
            .await;
    }
    let pins = parts.router.pins().await.unwrap();
    assert!(
        pins.iter()
            .any(|p| p.session_id == "s-marked" && p.mark.is_some()),
        "the round marks the 5-hour window's one priced pin: {pins:?}"
    );
    parts
        .clock_cell
        .store(now, std::sync::atomic::Ordering::SeqCst);
    // `s-laptop`: the key's one session, placed on `spare-plan` a minute after the key and failed over to `runway-plan`
    // a second later, as `s-moved` is, so the ledger holds two placements of its main at or after the key's generation.
    // The cooldown ends 30 seconds in, and a reload's purge on a clock stepped past its end drops it, so no account
    // answer carries it.
    let laptop_placed_at = now - 780_000;
    let laptop_turn = |request_id: &str, attempt: u32, account: &str, at: i64| {
        let snapshot = parts.router.snapshot();
        let laptop_row = snapshot
            .key("laptop")
            .expect("the laptop key is in the snapshot")
            .clone();
        phoebis_routing::SelectRequest {
            key_id: "laptop".into(),
            key_generation: laptop_generation,
            attempt,
            candidates: phoebis_routing::resolve(
                &snapshot,
                &laptop_row,
                "claude-sonnet-5",
                "claude-sonnet-5",
            )
            .expect("the runway pool allows claude-sonnet-5")
            .into_iter()
            .filter(|c| c.account_id == account)
            .collect(),
            now: at,
            received_at: laptop_placed_at,
            ..asked(
                &parts,
                key_generation,
                request_id,
                attempt,
                Some("s-laptop"),
            )
        }
    };
    let source = parts
        .router
        .select(laptop_turn("r-laptop", 1, "spare-plan", laptop_placed_at))
        .await
        .unwrap();
    let source_pin = match &source.result {
        phoebis_routing::SelectResult::Selected(selection) => selection.pin.clone(),
        other => panic!("the laptop session's first member answers a selection, not {other:?}"),
    };
    drop(source);
    parts
        .clock_cell
        .store(laptop_placed_at + 500, std::sync::atomic::Ordering::SeqCst);
    let spare = parts.router.snapshot();
    let spare_row = spare
        .account("spare-plan")
        .expect("the spare account is in the snapshot");
    parts
        .router
        .report(phoebis_routing::Report::Cooldown {
            account_id: "spare-plan".into(),
            row: phoebis_store::CooldownRow {
                account_id: "spare-plan".into(),
                scope: CooldownScope::Account,
                until: laptop_placed_at + 30_000,
                set_at: 0,
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: Some("r-laptop".into()),
                incarnation: spare_row.incarnation,
                spend_share: None,
            },
            refused_share: None,
            pin: source_pin,
            generations: phoebis_routing::Generations {
                incarnation: spare_row.incarnation,
                lifecycle: spare_row.lifecycle_generation,
                credential: spare
                    .credential_generation("spare-plan")
                    .expect("the snapshot holds the credential the seed committed for spare-plan"),
            },
        })
        .await;
    let landing = parts
        .router
        .select(phoebis_routing::SelectRequest {
            attempted: vec!["spare-plan".into()],
            ..laptop_turn("r-laptop", 2, "runway-plan", laptop_placed_at + 1_000)
        })
        .await
        .unwrap();
    let laptop_pin = match &landing.result {
        phoebis_routing::SelectResult::Selected(selection) => {
            assert_eq!(
                (selection.account.id.as_str(), selection.trace.moved),
                ("runway-plan", Some("cooldown")),
                "the laptop session's next attempt lands on the sibling as the failover's landing"
            );
            selection
                .pin
                .clone()
                .expect("a session's selection holds a pin")
        }
        other => panic!("the sibling answers the laptop session's landing, not {other:?}"),
    };
    drop(landing);
    parts.clock_cell.store(
        laptop_placed_at + 31_000,
        std::sync::atomic::Ordering::SeqCst,
    );
    parts.router.reload().await.unwrap();
    // Its later turn, renewed at its answer's end with usage, so the row's burn is decayed to the read, and a token
    // count the client sent behind it, so the session's newest request is the count and its last turn reads earlier.
    let laptop_turn_at = now - 420_000;
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: laptop_pin,
            now: laptop_turn_at + 900,
            usage: Some(phoebis_routing::PinUsage {
                input: 9_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    parts
        .clock_cell
        .store(now, std::sync::atomic::Ordering::SeqCst);
    // `runway-plan`'s 5-hour window at 0.97 with the reset two hours out, past the pool's ceiling, read after the
    // session's turn and ahead of no selection of the account, so the pin's runway to the ceiling reads 0 and bounded.
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "runway-plan".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: now - 120_000,
                ..Default::default()
            }
            .with(
                phoebis_routing::FIVE_HOUR,
                phoebis_routing::WindowReading {
                    utilization: 0.97,
                    reset: Some(now + 7_200_000),
                    observed_at: now - 120_000,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    // `spare-plan`'s 7-day window over the pool's weekly ceiling, so the pools answer holds a member at a line. No
    // session stands on the account, so no session's runway moves. Read after the laptop session's placements, since
    // the line would refuse the first of them on the account.
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "spare-plan".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: now - 120_000,
                ..Default::default()
            }
            .with(
                phoebis_routing::SEVEN_DAY,
                phoebis_routing::WindowReading {
                    utilization: 0.91,
                    reset: Some(now + 3 * DAY),
                    observed_at: now - 120_000,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    let laptop_request = |id: &str, at: i64| RequestRecord {
        pool_id: Some("runway".into()),
        model: "claude-sonnet-5".into(),
        canonical_model: "claude-sonnet-5".into(),
        ..request(
            laptop_generation,
            id,
            at,
            "laptop",
            "s-laptop",
            200,
            "succeeded",
        )
    };
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            attempts: 2,
            ..laptop_request("r-laptop", laptop_placed_at)
        },
        attempts: vec![
            AttemptRecord {
                cooldown_scope: Some("account".into()),
                cooldown_until: Some(laptop_placed_at + 30_000),
                input_tokens: None,
                output_tokens: None,
                cache_read_tokens: None,
                cache_write_5m_tokens: None,
                thinking_tokens: None,
                stop_reason: None,
                ..attempt(
                    "r-laptop",
                    1,
                    "spare-plan",
                    429,
                    "rate_limited",
                    laptop_placed_at,
                )
            },
            attempt(
                "r-laptop",
                2,
                "runway-plan",
                200,
                "succeeded",
                laptop_placed_at + 1_000,
            ),
        ],
        bodies: None,
    });
    parts.ledger.record(Record::Request {
        request: laptop_request("r-laptop-2", laptop_turn_at),
        attempts: vec![attempt(
            "r-laptop-2",
            1,
            "runway-plan",
            200,
            "succeeded",
            laptop_turn_at,
        )],
        bodies: None,
    });
    // A count's answer carries no `usage` block and no message id and streams nothing, so its request names no stream
    // instants and its attempt no usage and no message id, as the relay records one.
    let laptop_count_at = now - 300_000;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            kind: "count_tokens".into(),
            stream: false,
            ttfc_ms: None,
            stream_end_at: None,
            ..laptop_request("r-laptop-count", laptop_count_at)
        },
        attempts: vec![AttemptRecord {
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_5m_tokens: None,
            thinking_tokens: None,
            web_search_requests: None,
            web_fetch_requests: None,
            stop_reason: None,
            speed: None,
            inference_geo: None,
            cache_miss_reason: None,
            upstream_message_id: None,
            ..attempt(
                "r-laptop-count",
                1,
                "runway-plan",
                200,
                "succeeded",
                laptop_count_at,
            )
        }],
        bodies: None,
    });
    // The placements count reads the two pin events and the row the three requests, so the capture waits for both.
    fake_upstream::wait_for(Duration::from_secs(5), || {
        let landed = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT (SELECT COUNT(*) FROM events WHERE session_id = 's-laptop' \
                     AND kind IN ('pin_created', 'pin_migrated')), \
                     (SELECT COUNT(*) FROM requests WHERE session_id = 's-laptop')",
                    [],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
                )?)
            })
            .unwrap();
        (landed == (2, 3)).then_some(())
    })
    .await;
    // `slowed-plan` at 0.8 of its 5-hour window with the reset two hours out, read ahead of its pin's placement, and the
    // ledger's sample of the same head, so the account's hour in the analytics carries a 5-hour peak beside its pin.
    let slowed_bucket = phoebis_ledger::bucket_of(placed_at - 60_000);
    parts
        .router
        .report(phoebis_routing::Report::Sample {
            account_id: "slowed-plan".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: slowed_bucket * 1_000,
                ..Default::default()
            }
            .with(
                phoebis_routing::FIVE_HOUR,
                phoebis_routing::WindowReading {
                    utilization: 0.8,
                    reset: Some(now + 7_200_000),
                    observed_at: slowed_bucket * 1_000,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    parts
        .db
        .insert_samples(
            &[QuotaSampleRecord {
                account_id: "slowed-plan".into(),
                bucket: slowed_bucket,
                window: "five_hour".into(),
                utilization: Some(0.8),
                reset_at: Some(now + 7_200_000),
                source: phoebis_ledger::SampleSource::Head,
                observed_at: slowed_bucket * 1_000,
            }],
            None,
        )
        .unwrap();
    // Its pin `s-slowed` under `tablet`, placed a minute before the routing log's hour, its turn's 270 input tokens
    // folded over the 30-minute average that the pool's seed sets beside its ceiling of 0.95, to 0.15 a second, 0.15 of
    // the window an hour at the capture's rate. Its next turn, twenty minutes before the capture's instant, reads the
    // window reaching the ceiling of 0.95 more than an hour before its reset, a stretch past the pool's ten minutes, so
    // the selection slows the account and opens its span there, inside the hour after which the purge drops an entry
    // that no selection wrote again. At the capture's instant the span has stood two thirds of the 30-minute average,
    // so its ramp reads apart from the speed of 1 that no hold moved.
    let slowed_turn = |request_id: &str, at: i64| {
        let snapshot = parts.router.snapshot();
        let tablet_row = snapshot
            .key("tablet")
            .expect("the tablet key is in the snapshot")
            .clone();
        phoebis_routing::SelectRequest {
            key_id: "tablet".into(),
            key_generation: tablet_generation,
            canonical_model: SLOWED_MODEL.into(),
            folded_model: SLOWED_MODEL.into(),
            candidates: phoebis_routing::resolve(
                &snapshot,
                &tablet_row,
                SLOWED_MODEL,
                SLOWED_MODEL,
            )
            .expect("the slowed pool allows the model"),
            now: at,
            received_at: at,
            lane: lane_key(SLOWED_MODEL, "standard", "none", "-"),
            ..asked(&parts, key_generation, request_id, 1, Some("s-slowed"))
        }
    };
    let answer = parts
        .router
        .select(slowed_turn("r-slowed", placed_at))
        .await
        .unwrap();
    let slowed_pin = pin_of(&answer, "the slowed session's one member");
    drop(answer);
    // A subagent of the session placed beside main's first turn, ahead of the span and with no usage, so the row counts
    // two agents while no figure of the slow-down moves: its pin burns nothing, and no request of it meets a hold.
    let worker_model = "claude-sonnet-5";
    let worker = {
        let snapshot = parts.router.snapshot();
        let tablet_row = snapshot
            .key("tablet")
            .expect("the tablet key is in the snapshot")
            .clone();
        phoebis_routing::SelectRequest {
            agent_id: "worker-1".into(),
            parent_agent_id: Some("main".into()),
            canonical_model: worker_model.into(),
            folded_model: worker_model.into(),
            candidates: phoebis_routing::resolve(
                &snapshot,
                &tablet_row,
                worker_model,
                worker_model,
            )
            .expect("the slowed pool allows the model"),
            lane: lane_key(worker_model, "standard", "none", "-"),
            ..slowed_turn("r-slowed-worker", placed_at)
        }
    };
    let answer = parts.router.select(worker).await.unwrap();
    pin_of(&answer, "the slowed session's subagent");
    drop(answer);
    let slowed_at = now - 1_200_000;
    parts
        .router
        .report(phoebis_routing::Report::PinRenewed {
            pin: slowed_pin,
            now: slowed_at - 60_000,
            usage: Some(phoebis_routing::PinUsage {
                input: 270,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            request_class: Some("main".into()),
            ..slowed_turn("r-slowed-2", slowed_at)
        })
        .await
        .unwrap();
    drop(answer);
    let slowed = parts.router.projections("slowed").await.unwrap();
    assert!(
        slowed
            .iter()
            .filter_map(|p| p.slow_down)
            .any(|entry| entry.factor < 1.0),
        "the selection slows the account: {slowed:?}"
    );
    for (name, route) in [
        ("account", "/admin/accounts/business"),
        ("account_catalog", "/admin/accounts/business/catalog"),
        ("account_quota", "/admin/accounts/business/quota?range=7d"),
        ("account_usage", "/admin/accounts/business/usage"),
        ("accounts", "/admin/accounts"),
        ("analytics_accounts", "/admin/analytics/accounts?range=24h"),
        (
            "analytics_breakdown",
            "/admin/analytics/breakdown?range=24h&group_by=key",
        ),
        (
            "analytics_breakdown_accounts",
            "/admin/analytics/breakdown?range=24h&group_by=account",
        ),
        (
            "analytics_breakdown_speed",
            "/admin/analytics/breakdown?range=24h&group_by=speed",
        ),
        ("analytics_budgets", "/admin/analytics/budgets"),
        (
            "analytics_burn",
            "/admin/analytics/burn?range=24h&group_by=account",
        ),
        (
            "analytics_guardrails",
            "/admin/analytics/guardrails?range=24h",
        ),
        (
            "analytics_placements",
            "/admin/analytics/placements?range=24h",
        ),
        (
            "analytics_reconciliations",
            "/admin/analytics/reconciliations",
        ),
        (
            "analytics_refusal_categories",
            "/admin/analytics/refusal_categories?range=24h",
        ),
        ("analytics_rewrites", "/admin/analytics/rewrites?range=24h"),
        (
            "analytics_series",
            "/admin/analytics/series?range=24h&group_by=key",
        ),
        (
            "analytics_series_accounts",
            "/admin/analytics/series?range=24h&group_by=account",
        ),
        (
            "analytics_unused_allowance",
            "/admin/analytics/unused_allowance",
        ),
        ("dashboard", "/admin/dashboard"),
        ("guardrail_presets", "/admin/guardrails/presets"),
        (
            "guardrail_show",
            "/admin/guardrails/subagent-status-summary",
        ),
        ("guardrails", "/admin/guardrails"),
        ("keepalive_recipes", "/admin/keepalive/recipes"),
        ("key_models", "/admin/keys/desktop/models"),
        ("keys", "/admin/keys"),
        ("pool_pins", "/admin/pools/main/pins"),
        ("pool_traffic", "/admin/pools/main/traffic?range=24h"),
        ("pools", "/admin/pools"),
        ("pricing", "/admin/pricing"),
        ("request", "/admin/requests/r-failover"),
        ("request_bodies", "/admin/requests/r-captured/bodies"),
        ("session", "/admin/session"),
        ("sessions", "/admin/sessions"),
        ("sessions_costs", "/admin/sessions/costs"),
        ("settings", "/admin/settings"),
        ("system", "/admin/system"),
    ] {
        let response = get(app, route, Some(&cookie)).await;
        assert_eq!(response.status(), 200, "{route}");
        hold(
            &planted,
            name,
            &format!("GET {route}"),
            json(response).await,
        );
    }
    // Behind the loop, whose `system.json` holds the ledger's count of written records. Each call ends as sent, the one
    // end that leaves a row, under the account the key's or the pool's selection above names, and the four carry both
    // arms of `status` and of `error_code`.
    let call = |id: &str, received_at: i64, method: &str, path: &str, end: FeatureEnd| {
        Event::FeatureCall(FeatureCall {
            duration_ms: 240,
            end,
            id: id.into(),
            method: method.into(),
            path: path.into(),
            received_at,
        })
    };
    let sent = |feature: &'static str,
                account: &str,
                outcome: FeatureOutcome,
                status: Option<u16>,
                error_code: Option<&'static str>| FeatureEnd::Sent {
        account_id: account.into(),
        error_code,
        feature,
        key_id: "desktop".into(),
        outcome,
        status,
    };
    for event in [
        call(
            "fc-artifacts",
            now - 60_000,
            "POST",
            "/api/frame/artifacts",
            sent(
                "artifacts",
                "usage-seat",
                FeatureOutcome::Forwarded,
                Some(200),
                None,
            ),
        ),
        call(
            "fc-connector",
            now - 120_000,
            "POST",
            "/v1/mcp/srv_example",
            sent(
                "connectors",
                "business",
                FeatureOutcome::Forwarded,
                Some(200),
                None,
            ),
        ),
        call(
            "fc-servers",
            now - 180_000,
            "GET",
            "/v1/mcp_servers",
            sent(
                "connectors",
                "business",
                FeatureOutcome::Failed,
                None,
                Some("upstream_unreachable"),
            ),
        ),
        call(
            "fc-canceled",
            now - 240_000,
            "POST",
            "/v1/mcp/srv_example",
            sent(
                "connectors",
                "business",
                FeatureOutcome::Canceled,
                Some(200),
                None,
            ),
        ),
    ] {
        parts.bus.publish_fact(event).await;
    }
    let feature_calls = wait_json(app, "/admin/feature-calls", &cookie, |page| {
        page["feature_calls"].as_array().unwrap().len() == 4
    })
    .await;
    hold(
        &planted,
        "feature_calls",
        "GET /admin/feature-calls",
        feature_calls,
    );
    // A page of two of the four calls, so the page carries the cursor past it.
    let response = get(app, "/admin/feature-calls?limit=2", Some(&cookie)).await;
    assert_eq!(
        response.status(),
        200,
        "a page of the feature calls answers"
    );
    hold(
        &planted,
        "feature_calls_page",
        "GET /admin/feature-calls?limit=2",
        json(response).await,
    );
    // The route reads the block again, so the fake answers `business`'s once more and the read lands the same block at
    // the same instant, which leaves every capture after it as it was.
    parts.up.set_rule_after(
        0,
        common::LIMIT_RESETS_PATH,
        resets_answer(&business_resets),
    );
    let response = post(
        app,
        "/admin/accounts/business/limit-resets/read",
        "",
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), 200, "the limit resets read answers");
    hold(
        &planted,
        "account_limit_resets",
        "POST /admin/accounts/business/limit-resets/read",
        json(response).await,
    );
    // The pool's one captured row carries no request class, so the observing guardrail's answer holds an unmatched
    // verdict with its failing index, the shape the console's test panel reads.
    let response = post(
        app,
        "/admin/guardrails/test",
        r#"{"guardrail":"subagent-status-summary","pool_id":"main","limit":50}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), 200, "the dry run answers");
    hold(
        &planted,
        "guardrail_test",
        "POST /admin/guardrails/test",
        json(response).await,
    );
    // The same dry run over the key's requests, so the sample names the key it read.
    let response = post(
        app,
        "/admin/guardrails/test",
        r#"{"guardrail":"subagent-status-summary","key_id":"desktop","limit":50}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(response.status(), 200, "the key's dry run answers");
    hold(
        &planted,
        "guardrail_test_key",
        "POST /admin/guardrails/test",
        json(response).await,
    );
    // Main goes idle and a tick opens its idle window, so the overview carries a pool's row with its ten buckets for
    // the console to decode. It is read after the others, which show main busy. Main's report names no generation, so
    // it learns the current one from the refusal, as the mod does.
    let idle = |request_generation: Option<u64>| {
        let mut body = j!({
            "protocol": 1,
            "event": "state",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 8,
            "agent_id": "main",
            "state": "idle"
        });
        if let Some(request_generation) = request_generation {
            body["request_generation"] = request_generation.into();
        }
        body
    };
    let (status, refused) = common::report_answer(&parts.keepalive, &key_secret, &idle(None)).await;
    assert_ne!(status, 200, "a report under no generation is stale");
    common::report_as_the_mod(
        &parts.keepalive,
        &key_secret,
        idle(refused["request_generation"].as_u64()),
    )
    .await;
    parts.keepalive.step().await;
    // The engine's subscriber fell behind the bus once, as its lag entry records it, so the overview carries the gap's
    // instant.
    parts.keepalive.bus_gap(1, 0);
    let response = get(app, "/admin/keepalive/overview", Some(&cookie)).await;
    assert_eq!(response.status(), 200);
    hold(
        &planted,
        "keepalive_overview",
        "GET /admin/keepalive/overview",
        json(response).await,
    );
    // Held under the tables' name, which sets it apart from `pricing.json`, the same route over the shipped files.
    hold(
        &planted,
        "test_tables",
        "phoebis_ledger::test_tables",
        test_tables,
    );
    let probes = bound_probes(app, &cookie).await;
    hold(
        &planted,
        "bound_refusals",
        "PATCH /admin/pools/{id}",
        j!({ "probes": probes.clone() }),
    );
    // `hold` compares shapes, which a moved bound or sentence keeps; the web tests hold the form and the mock to
    // these values, so a route that moves one fails here instead of leaving them on the old answers.
    if std::env::var_os("PHOEBIS_WRITE_FIXTURES").is_none() {
        let committed: Value = serde_json::from_str(
            &std::fs::read_to_string(dir().join("bound_refusals.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(
            committed["body"]["probes"], probes,
            "a route answers a bound probe differently; re-capture and move the console's copy with it"
        );
    }
    let started = json(
        post(
            app,
            "/admin/oauth/sessions",
            r#"{"account_id":"business","login":"claude_ai"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    hold(
        &planted,
        "pairing_started",
        "POST /admin/oauth/sessions",
        started.clone(),
    );
    // A pairing answers only the session that started it, so the show reads the one the start opened under this
    // cookie. A pairing the seed opened would draw from the seeded source and move every id minted after it.
    let shown = format!(
        "/admin/oauth/sessions/{}",
        started["id"].as_str().expect("the started pairing's id")
    );
    let response = get(app, &shown, Some(&cookie)).await;
    assert_eq!(response.status(), 200, "{shown}");
    hold(
        &planted,
        "oauth_session",
        &format!("GET {shown}"),
        json(response).await,
    );

    // The pool `stand-by` over two accounts of no pool and its key `kiosk`, the routing log's story of a Pace pick
    // between two members of one tier. Created behind every capture of the pools, the keys and the pairing, so those
    // files keep their rows and the ids minted before them.
    let response = post(app, "/admin/pools", r#"{"id":"stand-by","label":"Stand-by","strategy":"pace","members":[{"account_id":"reset-cooldown","priority":0},{"account_id":"reset-used","priority":0}]}"#, Some(&cookie)).await;
    assert_eq!(response.status(), 201, "the stand-by pool is created");
    let kiosk = json(
        post(
            app,
            "/admin/keys",
            r#"{"id":"kiosk","label":"Kiosk","pool_id":"stand-by"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let kiosk_secret = kiosk["secret"]
        .as_str()
        .expect("a created key answers its secret once")
        .to_string();
    let planted = crate::planted(
        &[
            access_token,
            refresh_token,
            worn_access_token,
            worn_refresh_token,
        ],
        &[
            &key_secret,
            &wall_secret,
            &wall_rotated_secret,
            &tablet_secret,
            &laptop_secret,
            &kiosk_secret,
        ],
    );
    mirror_caught_up(&parts, baseline).await;

    // The routing log's hour, seeded after every other capture so its stories leave those files as they were.
    drop(selected);
    routing_stories(&parts, &cookie, key_generation, baseline, &planted).await;
    let hour_start = jiff::Timestamp::from_millisecond(hour_ago).unwrap();
    // The clock the start row stepped, so the page holds that row.
    let hour_end = jiff::Timestamp::from_millisecond(
        parts.clock_cell.load(std::sync::atomic::Ordering::SeqCst),
    )
    .unwrap();
    let every_kind = phoebis_ledger::DECISION_KINDS
        .iter()
        .chain([&"probe"])
        .chain(phoebis_ledger::EVENT_KINDS)
        .copied()
        .collect::<Vec<_>>()
        .join(",");
    // Above the hour's row count, since the default page of 25 would cut it and the capture holds every shape.
    let log_route =
        format!("/admin/routing-log?from={hour_start}&to={hour_end}&kinds={every_kind}&limit=200");
    let kinds_of = |log: &Value, row_type: &str| {
        log["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["type"] == row_type)
            .map(|row| row["kind"].as_str().unwrap().to_string())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let named = |kinds: &[&str]| {
        kinds
            .iter()
            .map(|k| k.to_string())
            .collect::<std::collections::BTreeSet<_>>()
    };
    // `pin_released` stands in the kinds for the rows an older build stored, and no build writes it, so the wait reads
    // every other kind.
    let written: Vec<&str> = phoebis_ledger::EVENT_KINDS
        .iter()
        .copied()
        .filter(|kind| *kind != "pin_released")
        .collect();
    // The guardrail block's record is try-sent, so the capture waits for it beside the kinds.
    let log = wait_json(app, &log_route, &cookie, |log| {
        kinds_of(log, "decision") == named(phoebis_ledger::DECISION_KINDS)
            && kinds_of(log, "event") == named(&written)
            && log["rows"].as_array().unwrap().iter().any(|row| {
                row["type"] == "decision"
                    && row["kind"] == "refused"
                    && row["refusal"]["kind"] == "guardrail"
            })
    })
    .await;
    assert!(
        log["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["type"] == "decision" && row["probe"] == true),
        "the hour holds a probe's decision"
    );
    assert!(
        log["next_cursor"].is_null(),
        "the capture holds the hour whole"
    );
    let decision_route = "/admin/requests/r-static/decisions/1";
    let decision = wait_json(app, decision_route, &cookie, |record| {
        record["outcome"]["completion"]["status"] == 200
            && record["outcome"]["completion"]["cache_map_written"].is_array()
    })
    .await;
    assert_eq!(
        decision["outcome"]["completion"]["hit"], true,
        "the placement read its static prefix"
    );
    for block in ["candidates", "walk"] {
        assert!(
            decision[block].as_array().is_some_and(|b| !b.is_empty()),
            "{block}"
        );
    }
    for block in ["pin", "request", "settings"] {
        assert!(decision[block].is_object(), "{block}");
    }
    let chosen = decision["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["verdict"] == "chosen")
        .expect("one member is the chosen one");
    let hash = chosen["prefix"]["static"]["hash"].as_str().unwrap_or("");
    assert!(
        hash.len() == 64
            && hash
                .chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)),
        "the static lookup names the boundary as the affinity map keys it: {hash}"
    );
    assert!(
        chosen["prefix"]["static_match"]["ttl_ms"]
            .as_i64()
            .is_some_and(|ttl| ttl > 0),
        "the static rung accepted a live entry: {}",
        chosen["prefix"]
    );
    let started = log["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["kind"] == "router_started")
        .expect("the hour holds the start row");
    assert!(
        started["detail"]["down_since"].as_i64().unwrap() < started["at"].as_i64().unwrap(),
        "the start dates its gap from a row written before it: {started}"
    );
    // A Pace pick's record beside the placement's: its first-tier candidate reads the Fable reservation, which no
    // candidate of a placement reads. The wait reads the completion's cache map, which a later write than the record
    // adds.
    let pick_route = "/admin/requests/r-warm/decisions/1";
    let pick = wait_json(app, pick_route, &cookie, |record| {
        record["candidates"].is_array()
            && record["outcome"]["completion"]["cache_map_written"]
                .as_array()
                .is_some_and(|map| !map.is_empty())
    })
    .await;
    let failover = json(get(app, "/admin/requests/r-failover", Some(&cookie)).await).await;
    let phases = &failover["request"]["phases"];
    assert!(
        phases["written_at"].as_i64().unwrap() < phases["head_at"].as_i64().unwrap(),
        "the serving attempt's write precedes the request's head: {phases}"
    );
    // A refusal's record, which names why it looked up no pin.
    let refused_route = "/admin/requests/r-refused/decisions/1";
    let refused = wait_json(app, refused_route, &cookie, |record| {
        record["pin_reason"].is_string()
    })
    .await;
    // The decisions of one request under its filter, a page of one, so the page carries the cursor and the counts.
    let request_log_route = "/admin/routing-log?request=r-capped&limit=1";
    let request_log = json(get(app, request_log_route, Some(&cookie)).await).await;
    for (name, route, body) in [
        ("decision", decision_route.to_string(), decision),
        ("decision_pick", pick_route.to_string(), pick),
        ("decision_refused", refused_route.to_string(), refused),
        ("routing_log", log_route, log),
        (
            "routing_log_request",
            request_log_route.to_string(),
            request_log,
        ),
    ] {
        hold(&planted, name, &format!("GET {route}"), body);
    }
    // A second use of `business`'s resets that the upstream refused, naming why and the two instants the claim answer
    // carries, so a capture holds them. It follows the routing log's capture, so the log's hour keeps its rows.
    parts.up.set_rule_after(
        0,
        common::CLAIM_PATH,
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"result":"refused","reason":"cooldown","resets_left":1,"cleared":[],"cooldown_until":"2026-10-12T12:16:40Z","weekly_resets_at":"2026-10-15T12:00:00Z"}"#
                .to_vec(),
        },
    );
    let refused_use_route = "/admin/accounts/business/limit-resets/rg-business-2/use";
    let response = post(app, refused_use_route, "", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "the refused use answers");
    hold(
        &planted,
        "account_limit_reset_refused",
        &format!("POST {refused_use_route}"),
        json(response).await,
    );

    // The seat, which the key selects for Artifacts, becomes the pool's own Artifacts choice too and then passes its
    // plan's end, so the attention list holds an item of each kind of selection under the ended account. The pool's
    // write moves its row and the change log, so it stands behind every capture that reads either. The mirror's
    // copy of the change lands ahead of the replay below, which holds the ledger's writer.
    let response = patch(
        app,
        "/admin/pools/main",
        r#"{"feature_accounts":{"artifacts":"usage-seat"}}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status(),
        200,
        "the pool selects the seat for Artifacts"
    );
    mirror_caught_up(&parts, baseline).await;
    assert!(parts.store.set_plan_ended("usage-seat", now - DAY).unwrap());
    parts.router.reload().await.unwrap();
    let response = get(app, "/admin/attention", Some(&cookie)).await;
    assert_eq!(response.status(), 200, "/admin/attention");
    hold(
        &planted,
        "attention",
        "GET /admin/attention",
        json(response).await,
    );

    // Last, since it steps the clock: the refusal of a replay whose bound passed while the writer held a batch on the
    // capped file, then the writer freed.
    hold(
        &planted,
        "replay_held",
        "POST /admin/ledger/parked/replay",
        replay_held(&parts, &cookie).await,
    );
}

/// The `503` body of a replay asked for while the writer holds a batch past the route's bound. The batch is a row too
/// wide for the capped file, and the clock steps past the bound while the replay waits, then a hold at a time once the
/// disk is freed, until the batch lands.
async fn replay_held(parts: &common::Full, cookie: &str) -> Value {
    common::hold_the_writer(
        parts,
        request(0, "held", common::NOW, "desktop", "s1", 200, "succeeded"),
        vec![],
    )
    .await;
    let asked = tokio::spawn({
        let (app, cookie) = (parts.app.clone(), cookie.to_string());
        async move { post(&app, "/admin/ledger/parked/replay", "", Some(&cookie)).await }
    });
    stays_for(Duration::from_millis(400), || !asked.is_finished()).await;
    common::step_past_replay_bound(parts);
    let refused = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("the route answers once its bound passed")
        .unwrap();
    assert_eq!(refused.status(), 503);
    let body = json(refused).await;
    common::free_the_writer(parts).await;
    body
}

/// A selection of the desktop key on `claude-sonnet-5` at the capture's instant, as the relay asks for its first
/// wire attempt: no prefix chains and no holds, each story setting what it reads, under the story's session or one of
/// the request's own.
fn asked(
    parts: &common::Full,
    key_generation: i64,
    request_id: &str,
    seq: u32,
    session: Option<&str>,
) -> phoebis_routing::SelectRequest {
    let snapshot = parts.router.snapshot();
    let key_row = snapshot
        .key("desktop")
        .expect("the desktop key is in the snapshot")
        .clone();
    phoebis_routing::SelectRequest {
        request_id: request_id.into(),
        attempt: 1,
        seq,
        key_id: "desktop".into(),
        key_generation,
        agent_id: "main".into(),
        session_id: session.map_or_else(|| format!("s-{request_id}"), String::from),
        canonical_model: "claude-sonnet-5".into(),
        folded_model: "claude-sonnet-5".into(),
        candidates: phoebis_routing::resolve(
            &snapshot,
            &key_row,
            "claude-sonnet-5",
            "claude-sonnet-5",
        )
        .expect("the pool's model rules allow claude-sonnet-5"),
        portability: phoebis_routing::Portability::Portable,
        bind_cause: None,
        credit_account: None,
        attempted: Vec::new(),
        now: common::NOW,
        received_at: common::NOW,
        fallback_ms: 60_000,
        revision: snapshot.revision,
        probe: None,
        count: false,
        request_class: None,
        context_compacted: false,
        boundaries: Arc::from([]),
        client: ClientClass::ClaudeCode,
        entrypoint: None,
        static_boundaries: Arc::from([]),
        marker: false,
        parent_agent_id: None,
        failed_over: None,
        pin_ended: false,
        keepalive_stopped: false,
        holds: Vec::new(),
        dialed: false,
        held_out: false,
        lane: lane_key("claude-sonnet-5", "standard", "none", "-"),
        fast: false,
        classifier: false,
        body_tokens: 0,
        effort: None,
    }
}

/// What the relay reads as the cause of a body of the hold class whose third message names a document by its file id. A
/// block cause fills each member of the pin's bind, which the top-level `container` leaves without a block.
fn document_cause() -> phoebis_store::BindCause {
    phoebis_store::BindCause {
        kind: phoebis_store::BindCauseKind::File,
        block_type: Some("document".into()),
        message_index: Some(2),
    }
}

/// The answer the request `request_id` would have reported: its static chain and one message boundary written on
/// `business`, the cache map its decision `seq` then holds.
fn warmed(
    parts: &common::Full,
    key_generation: i64,
    request_id: &str,
    root: &str,
    static_hash: &str,
) -> phoebis_routing::Report {
    let now = common::NOW;
    phoebis_routing::Report::Affinity(phoebis_routing::AffinityReport {
        account_id: "business".into(),
        incarnation: parts
            .router
            .snapshot()
            .account("business")
            .expect("the business account is in the snapshot")
            .incarnation,
        key_id: "desktop".into(),
        key_generation,
        canonical_model: "claude-sonnet-5".into(),
        lane: lane_key("claude-sonnet-5", "standard", "none", "-"),
        root: root.into(),
        static_boundaries: Arc::from([static_hash.to_string()]),
        message_boundaries: Arc::from([format!("m-{request_id}")]),
        static_sizes: vec![31_200],
        static_hold_ttls: vec![(0, 3_600_000)],
        static_ttl_ms: Some(3_600_000),
        message_ttl_ms: Some(300_000),
        cache_touched: true,
        prefix_tokens: 31_200,
        now,
        cache_write_5m_tokens: None,
        cache_write_1h_tokens: None,
        uniform_ttl_ms: None,
        request_id: request_id.into(),
        seq: 1,
        attempt: 1,
        message_id: None,
    })
}

/// One decision of each kind through the harness's router, at the capture's instant, and one event of each kind the
/// ledger writes inside the hour before it: the router's own where a report or an admin action provokes it, the rest
/// recorded as their writers build them. The use of a limit reset goes through its route, whose answer is held here.
async fn routing_stories(
    parts: &common::Full,
    cookie: &str,
    key_generation: i64,
    baseline: u64,
    planted: &[String],
) {
    use phoebis_routing::{
        Generations, Portability, Report, RouterEvent, SelectRequest, SelectResult,
    };
    let app = &parts.app;
    let now = common::NOW;
    let hour_ago = now - 3_600_000;
    let account_of = |answer: &phoebis_routing::SelectAnswer| match &answer.result {
        SelectResult::Selected(selection) => selection.account.id.clone(),
        other => panic!("a selection, not {other:?}"),
    };
    let patched = |body: &'static str| async move {
        let response = patch(app, "/admin/pools/main", body, Some(cookie)).await;
        assert_eq!(response.status(), 200, "{body}");
    };
    // The stories run on the pool's two serving members, so the usage-based seat the earlier captures read leaves
    // the pool first.
    let response = common::put(
        app,
        "/admin/pools/main/members",
        r#"{"members":[{"account_id":"business","priority":0,"budget_monthly_usd":30.0},{"account_id":"direct","priority":1,"budget_monthly_usd":50.0}]}"#,
        Some(cookie),
    )
    .await;
    assert_eq!(response.status(), 200, "the seat leaves the pool");

    // Placed by the static prefix: a session warms the shared static chain on business, and a fresh session lands
    // there by it. The pool places a main conversation by its warm prefix for this.
    patched(r#"{"session_placement":"by_warm_prefix"}"#).await;
    mirror_caught_up(parts, baseline).await;
    let static_hash = "9c1f6b0e4d2a8f73b5e1c0d9a7f3e2b14c6d8e0f2a4b6c8d0e1f3a5b7c9d1e3f";
    let warm = parts
        .router
        .select(SelectRequest {
            attempted: vec!["direct".into()],
            ..asked(parts, key_generation, "r-warm", 1, Some("s-warm"))
        })
        .await
        .unwrap();
    assert_eq!(account_of(&warm), "business");
    drop(warm);
    parts
        .router
        .report(warmed(
            parts,
            key_generation,
            "r-warm",
            "s-warm",
            static_hash,
        ))
        .await;
    let by_prefix = parts
        .router
        .select(SelectRequest {
            static_boundaries: Arc::from([static_hash.to_string()]),
            portability: Portability::Hold,
            bind_cause: Some(document_cause()),
            marker: true,
            ..asked(parts, key_generation, "r-static", 1, Some("s-static"))
        })
        .await
        .unwrap();
    match &by_prefix.result {
        SelectResult::Selected(selection) => assert_eq!(
            (
                selection.account.id.as_str(),
                selection.trace.placement.as_ref().map(|p| p.rung)
            ),
            ("business", Some("static"))
        ),
        other => panic!("the warm static prefix places the request, not {other:?}"),
    }
    drop(by_prefix);
    parts
        .router
        .report(warmed(
            parts,
            key_generation,
            "r-static",
            "s-static",
            static_hash,
        ))
        .await;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            ..request(
                key_generation,
                "r-static",
                now - 1_000,
                "desktop",
                "s-static",
                200,
                "succeeded",
            )
        },
        attempts: vec![AttemptRecord {
            // The decision record's completion reads this attempt, so the captured record carries an answer that
            // dropped nothing.
            input_transformations: Some(Default::default()),
            ..attempt("r-static", 1, "business", 200, "succeeded", now - 1_000)
        }],
        bodies: None,
    });
    // The mirror writes the two pins' rows on its own task. Waiting for both keeps their ids ahead of the registry row
    // of the patch below on every capture.
    events_landed(parts, "pin_created", "session_id", "s-warm", 1).await;
    events_landed(parts, "pin_created", "session_id", "s-static", 1).await;

    // Renewed, then held: with a cap of one the renewal's slot stays taken while a fresh session asks for the same
    // account, and the placement after the wait takes it once freed.
    patched(r#"{"in_flight_cap":1}"#).await;
    mirror_caught_up(parts, baseline).await;
    let busy = parts
        .router
        .select(SelectRequest {
            request_class: Some("main".into()),
            ..asked(parts, key_generation, "r-renew", 1, Some("s-warm"))
        })
        .await
        .unwrap();
    assert_eq!(account_of(&busy), "business");
    let held = parts
        .router
        .select(SelectRequest {
            attempted: vec!["direct".into()],
            ..asked(parts, key_generation, "r-held", 1, Some("s-held"))
        })
        .await
        .unwrap();
    let hold = match held.result {
        SelectResult::Held(hold) => hold,
        other => panic!("the account at its cap holds the request, not {other:?}"),
    };

    // Held on its cohort: under the pool's cohort placement, which the story sets and takes back, a marked subagent of
    // a fresh session whose static prefix is warm on business waits there while the account stands at its cap.
    patched(r#"{"subagent_placement":"by_cohort"}"#).await;
    mirror_caught_up(parts, baseline).await;
    let cohort = parts
        .router
        .select(SelectRequest {
            agent_id: "worker-c".into(),
            parent_agent_id: Some("main".into()),
            static_boundaries: Arc::from([static_hash.to_string()]),
            marker: true,
            attempted: vec!["direct".into()],
            ..asked(parts, key_generation, "r-cohort", 1, Some("s-cohort"))
        })
        .await
        .unwrap();
    assert!(
        matches!(&cohort.result, SelectResult::Held(hold) if hold.cohort.as_deref() == Some("business")),
        "the subagent waits on its cohort's account, not {:?}",
        cohort.result
    );
    drop(cohort);
    patched(r#"{"subagent_placement":"by_strategy"}"#).await;
    mirror_caught_up(parts, baseline).await;

    // Held, then exhausted: with both members at their cap no slot frees within the pool's 60-second bound, so the
    // relay marks the wait run out, passes the other member over once the request's one bound has passed, and the
    // selection after finds both attempted with no leg dialed, answered as a pool at its cap. Its id sorts below the
    // held and exhausted stories', whose rows the console's decoder tests read first.
    let direct_busy = parts.router.in_flight().dispatched("direct", now);
    let capped = parts
        .router
        .select(asked(parts, key_generation, "r-capped", 1, None))
        .await
        .unwrap();
    let wait = match capped.result {
        SelectResult::Held(hold) => phoebis_routing::HoldFacts {
            held_ms: 60_000,
            ran_out: true,
            ..hold
        },
        other => panic!("a pool with every member at its cap holds the request, not {other:?}"),
    };
    let passed = parts
        .router
        .select(SelectRequest {
            attempted: vec![wait.account_id.clone()],
            holds: vec![wait.clone()],
            ..asked(parts, key_generation, "r-capped", 2, None)
        })
        .await
        .unwrap();
    let passed_over = match passed.result {
        SelectResult::Held(hold) => hold.account_id,
        other => panic!("the other member at its cap holds the request too, not {other:?}"),
    };
    assert_ne!(
        passed_over, wait.account_id,
        "the second hold is on the other member"
    );
    let exhausted = parts
        .router
        .select(SelectRequest {
            attempted: vec![wait.account_id.clone(), passed_over],
            holds: vec![wait],
            held_out: true,
            ..asked(parts, key_generation, "r-capped", 3, None)
        })
        .await
        .unwrap();
    assert_eq!(
        exhausted.result,
        SelectResult::Exhausted(phoebis_routing::Exhaustion::Untimed),
        "with both members attempted the run-out exhausts the pool untimed"
    );
    drop(direct_busy);
    drop(busy);
    let after_hold = parts
        .router
        .select(SelectRequest {
            attempted: vec!["direct".into()],
            holds: vec![phoebis_routing::HoldFacts {
                held_ms: 800,
                ..hold
            }],
            ..asked(parts, key_generation, "r-held", 2, Some("s-held"))
        })
        .await
        .unwrap();
    assert_eq!(account_of(&after_hold), "business");
    drop(after_hold);
    // The session's first pin, since its held turn placed none, lands on the mirror's own task. Waiting for it keeps
    // its id ahead of the registry row of the patch below on every capture.
    events_landed(parts, "pin_created", "session_id", "s-held", 1).await;
    patched(r#"{"in_flight_cap":16}"#).await;
    mirror_caught_up(parts, baseline).await;

    // Moved for its account's state: the operator pauses the account a session sits on, the session's next request
    // lands on the sibling as a move under `paused`, and the account is resumed for the stories after it.
    let response = post(app, "/admin/accounts/business/pause", "", Some(cookie)).await;
    assert_eq!(response.status(), 204, "the account is paused");
    mirror_caught_up(parts, baseline).await;
    let paused_off = parts
        .router
        .select(SelectRequest {
            request_class: Some("main".into()),
            ..asked(parts, key_generation, "r-paused", 1, Some("s-held"))
        })
        .await
        .unwrap();
    assert!(
        matches!(&paused_off.result, SelectResult::Selected(s) if s.account.id == "direct" && s.trace.moved == Some("paused")),
        "the paused account's session moves to the sibling, not {:?}",
        paused_off.result
    );
    drop(paused_off);
    // The move's row lands on the mirror's own task. Waiting for it keeps its id ahead of the registry row of the
    // resume below on every capture.
    events_landed(parts, "pin_migrated", "session_id", "s-held", 1).await;
    let response = post(app, "/admin/accounts/business/resume", "", Some(cookie)).await;
    assert_eq!(response.status(), 204, "the account is resumed");
    mirror_caught_up(parts, baseline).await;

    // A keepalive probe renews its pin.
    let probe = parts
        .router
        .select(SelectRequest {
            probe: Some(phoebis_routing::Holder {
                account_id: "business".into(),
                incarnation: parts
                    .router
                    .snapshot()
                    .account("business")
                    .expect("the business account is in the snapshot")
                    .incarnation,
            }),
            ..asked(parts, key_generation, "r-probe", 1, Some("s-warm"))
        })
        .await
        .unwrap();
    drop(probe);

    // Moved: the pinned account's five-hour window is spent, so its session leaves for the sibling.
    parts
        .router
        .report(Report::Sample {
            account_id: "business".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: now,
                ..Default::default()
            }
            .with(
                phoebis_routing::FIVE_HOUR,
                phoebis_routing::WindowReading {
                    utilization: 1.0,
                    reset: Some(now + 3_600_000),
                    observed_at: now,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: Some("r-probe".into()),
        })
        .await;
    let moved = parts
        .router
        .select(SelectRequest {
            request_class: Some("main".into()),
            ..asked(parts, key_generation, "r-move", 1, Some("s-warm"))
        })
        .await
        .unwrap();
    assert_eq!(account_of(&moved), "direct");
    drop(moved);

    // Held for the move's head: the session's next request arrives before the head of the request that moved it. Each
    // id of the stories below sorts below the held and exhausted stories' above, whose rows the console's decoder tests
    // read first among the rows of one instant.
    let rewrite = parts
        .router
        .select(SelectRequest {
            request_class: Some("main".into()),
            ..asked(parts, key_generation, "r-head-wait", 1, Some("s-warm"))
        })
        .await
        .unwrap();
    assert!(
        matches!(&rewrite.result, SelectResult::Held(hold) if hold.reason == HoldReason::Rewrite),
        "the moved pin's next request waits for the move's head, not {:?}",
        rewrite.result
    );
    drop(rewrite);

    // Held by the slow-down: two more turns of `s-slowed` under `tablet`, inside the span its second turn opened. The
    // first measures the pin's cycle from the second turn's dispatch, and the second waits its part of the plan.
    let tablet_generation = parts.store.api_key("tablet").unwrap().unwrap().created_at;
    let slowed_turn = |request_id: &str| {
        let snapshot = parts.router.snapshot();
        let tablet_row = snapshot
            .key("tablet")
            .expect("the tablet key is in the snapshot")
            .clone();
        SelectRequest {
            key_id: "tablet".into(),
            key_generation: tablet_generation,
            canonical_model: SLOWED_MODEL.into(),
            folded_model: SLOWED_MODEL.into(),
            candidates: phoebis_routing::resolve(
                &snapshot,
                &tablet_row,
                SLOWED_MODEL,
                SLOWED_MODEL,
            )
            .expect("the slowed pool allows the model"),
            lane: lane_key(SLOWED_MODEL, "standard", "none", "-"),
            request_class: Some("main".into()),
            ..asked(parts, key_generation, request_id, 1, Some("s-slowed"))
        }
    };
    let measured = parts
        .router
        .select(slowed_turn("r-damped-1"))
        .await
        .unwrap();
    let slowed_pin = match &measured.result {
        SelectResult::Selected(selection) => selection
            .pin
            .clone()
            .expect("a session's selection holds a pin"),
        other => panic!("the slowed session's turn answers a selection, not {other:?}"),
    };
    drop(measured);
    // The turn's answer read 9,000 input tokens, so the pin's burn holds the window over its ceiling at the next turn.
    parts
        .router
        .report(Report::PinRenewed {
            pin: slowed_pin,
            now,
            usage: Some(phoebis_routing::PinUsage {
                input: 9_000,
                ..phoebis_routing::PinUsage::default()
            }),
            keepalive: false,
            cache_ttl_ms: 300_000,
            fast: false,
            turn_end: phoebis_routing::RenewalEnd::Turn,
            thinking_tokens: None,
            input_transformations: None,
        })
        .await;
    let slowed = parts
        .router
        .select(slowed_turn("r-damped-2"))
        .await
        .unwrap();
    assert!(
        matches!(&slowed.result, SelectResult::Held(hold) if hold.reason == HoldReason::SlowDown),
        "the slowed pin's turn waits its part, not {:?}",
        slowed.result
    );
    drop(slowed);

    // Overage entered and left, and a credits reading that stops fast mode. A pending reading of an account is
    // replaced by a newer one, so each edge's row is waited for before the reading that ends it is sent. The wait reads
    // `business`'s rows alone, since `worn-plan` entered overage ahead of the stories.
    for (in_use, at, kind) in [
        (true, now - 60_000, "overage_started"),
        (false, now, "overage_ended"),
    ] {
        parts
            .router
            .report(Report::Overage {
                account_id: "business".into(),
                evidence: phoebis_routing::OverageEvidence {
                    in_use,
                    since: in_use.then_some(at),
                    reset: Some(now + 3_600_000),
                    observed_at: at,
                    source: phoebis_routing::EvidenceSource::Head,
                    incarnation: 1,
                },
                incarnation: 1,
            })
            .await;
        fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
            let rows = parts
                .db
                .read_blocking(|c| {
                    Ok(c.query_row(
                        "SELECT COUNT(*) FROM events WHERE kind = ?1 AND account_id = 'business'",
                        [kind],
                        |r| r.get::<_, i64>(0),
                    )?)
                })
                .unwrap();
            (rows > 0).then_some(())
        })
        .await;
    }
    parts
        .router
        .report(Report::Credits {
            account_id: "business".into(),
            state: phoebis_routing::CreditsState {
                enabled: false,
                disabled_reason: Some("out_of_credits".into()),
                utilization: Some(0.25),
                observed_at: now,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;

    // An operator clears a cooldown.
    let cleared = common::delete(
        app,
        "/admin/accounts/business/cooldowns/model:claude-haiku-4-5-20251001",
        Some(cookie),
    )
    .await;
    assert_eq!(cleared.status(), 204);

    // Exhausted: every member cooling. Between the two cooldowns a keepalive probe of `s-static`'s pin, whose account
    // cools while its sibling could serve, answers its pin's standing.
    for account_id in ["business", "direct"] {
        parts
            .router
            .report(Report::Cooldown {
                account_id: account_id.into(),
                row: phoebis_store::CooldownRow {
                    account_id: account_id.into(),
                    scope: CooldownScope::Account,
                    until: now + 600_000,
                    set_at: now,
                    reason: "rate_limit".into(),
                    window: "five_hour".into(),
                    source_request_id: Some("r-move".into()),
                    incarnation: 1,
                    spend_share: None,
                },
                refused_share: None,
                pin: None,
                generations: Generations {
                    incarnation: 1,
                    lifecycle: 1,
                    credential: 1,
                },
            })
            .await;
        if account_id == "business" {
            let pinned = parts
                .router
                .select(SelectRequest {
                    probe: Some(phoebis_routing::Holder {
                        account_id: "business".into(),
                        incarnation: 1,
                    }),
                    portability: Portability::Hold,
                    static_boundaries: Arc::from([static_hash.to_string()]),
                    marker: true,
                    ..asked(parts, key_generation, "r-cooled-probe", 1, Some("s-static"))
                })
                .await
                .unwrap();
            assert!(
                matches!(
                    pinned.result,
                    SelectResult::Exhausted(phoebis_routing::Exhaustion::Pinned { .. })
                ),
                "the probe answers its pin's cooling account, not {:?}",
                pinned.result
            );
        }
    }
    let exhausted = parts
        .router
        .select(asked(parts, key_generation, "r-exhausted", 1, None))
        .await
        .unwrap();
    assert!(
        matches!(exhausted.result, SelectResult::Exhausted(_)),
        "every member cooling exhausts the pool, not {:?}",
        exhausted.result
    );

    // Refused: a key revoked between its admission and its selection, which the router re-reads only for a request
    // admitted under an older registry.
    let refused = parts
        .router
        .select(SelectRequest {
            key_id: "retired".into(),
            revision: 0,
            ..asked(parts, key_generation, "r-refused", 1, None)
        })
        .await
        .unwrap();
    assert!(matches!(refused.result, SelectResult::Refused(_)));

    // The `r-blocked` request row sits 0.6 s before the captured hour, and a refusal's `received_at` is its `at`, so
    // the block's record takes the hour's first instant to land in the log.
    parts.router.record_refusal(
        phoebis_routing::RefusedRequest {
            request_id: "r-blocked".into(),
            attempt: 1,
            seq: 1,
            at: hour_ago,
            key_id: "desktop".into(),
            key_generation,
            agent_id: "main".into(),
            parent_agent_id: None,
            session_id: None,
            request_class: Some("auxiliary".into()),
            canonical_model: "claude-sonnet-5-5".into(),
            lane: Default::default(),
            flags: Default::default(),
            chain: Default::default(),
            attempted: Vec::new(),
            holds: Vec::new(),
            client: ClientClass::ClaudeCode,
            client_version: Some("2.1.310".into()),
        },
        phoebis_routing::RefusalFacts {
            kind: "guardrail",
            code: "guardrail_blocked",
            reason: "Large auxiliary requests".into(),
        },
    );

    // The kinds no story of this harness writes, each as its writer builds it: the harness's router prices the burn of
    // two seeded pins alone, the marked pin, whose round ran 26 hours back, and the slowed account's pin, so no story
    // marks a pin, books a reservation or slows an account, and the round, its mark leaving with the pin's move, another
    // pin's mark healed, a booking its request ended without usage and a slow-down's span are seeded here.
    let at = |minute: i64| hour_ago + minute * 60_000;
    let routed = [
        RouterEvent::SheddingRound {
            account_id: "business".into(),
            pool_id: "main".into(),
            request_id: "r-failover".into(),
            pin: PinKey::new("desktop", "s1", "main", "claude-sonnet-5"),
            round: Box::new(phoebis_routing::ShedRoundFacts {
                window: "five_hour".into(),
                utilization: 0.71,
                projection: 0.99,
                horizon: at(2) + 2_400_000,
                ceiling: 0.95,
                trigger: "projection",
                stretch_ms: None,
                threshold_ms: None,
                factor: None,
                unit: "window_share",
                rewrite_unit: "pro_week",
                burn_average_seconds: 1_800,
                shed_cap: 0.2,
                burn_sum: 0.12,
                excess: 0.06,
                target: 0.024,
                mark_share: 0.1,
                removed: 0.07,
                warm_sessions: "when_needed",
                pins: vec![phoebis_routing::ShedPinFacts {
                    key_id: "desktop".into(),
                    session_id: "s0".into(),
                    agent_id: "main".into(),
                    model: "claude-sonnet-5".into(),
                    cold: true,
                    burn: Some(0.07),
                    last_input_tokens: 48_100,
                    dropped_thinking_tokens: Some(12_000),
                    per_rewrite: Some(0.004),
                    per_drop: Some(0.0064),
                    marked: true,
                    rewrite: Some(0.005),
                    rewrite_window: Some("seven_day"),
                    planned: Some("direct".into()),
                    runway_ms: None,
                    skip: None,
                    note: None,
                }],
                marks: vec![phoebis_routing::PinKeyFacts {
                    key_id: "desktop".into(),
                    session_id: "s0".into(),
                    agent_id: "main".into(),
                    model: "claude-sonnet-5".into(),
                }],
                outcome: "marked 1".into(),
                reason: None,
                dwell_seconds: 900,
                dwell_until: at(2) + 900_000,
            }),
            at: at(2),
        },
        RouterEvent::MarkCleared {
            account_id: "business".into(),
            pin: PinKey::new("desktop", "s0", "main", "claude-sonnet-5"),
            reason: "moved",
            marked_at: at(2),
            marked_on: "business".into(),
            marked_window: "five_hour".into(),
            projection: None,
            stretch_ms: None,
            threshold_ms: None,
            limit: None,
            pool_id: Some("main".into()),
            at: at(7),
        },
        // A projection over the ceiling still heals under the wall, the line of a horizon at the window's reset.
        RouterEvent::MarkCleared {
            account_id: "business".into(),
            pin: PinKey::new("desktop", "s2", "main", "claude-sonnet-5"),
            reason: "healed",
            marked_at: at(10),
            marked_on: "business".into(),
            marked_window: "five_hour".into(),
            projection: Some(0.97),
            stretch_ms: None,
            threshold_ms: None,
            limit: Some(1.0),
            pool_id: Some("main".into()),
            at: at(24),
        },
        RouterEvent::ReservationExpired {
            account_id: "business".into(),
            request_id: "r-failover".into(),
            attempt: 1,
            cause: "canceled",
            shares: std::collections::BTreeMap::from([
                ("five_hour".to_string(), 0.004),
                ("seven_day".to_string(), 0.0007),
            ]),
            age_ms: 42_000,
            at: at(18),
        },
        RouterEvent::WarmPrefixExpired {
            account_id: "direct".into(),
            key_id: "desktop".into(),
            root: "s0".into(),
            model: "claude-sonnet-5".into(),
            lane: lane_key("claude-sonnet-5", "standard", "none", "-"),
            entries: 3,
            deepest: phoebis_routing::ExpiredPrefix {
                tier: "message",
                depth: 3,
                prefix_tokens: 52_000,
                ttl_ms: 300_000,
                account_id: "direct".into(),
                written_at: at(-3),
            },
            cause: "ttl",
            pool_id: Some("main".into()),
            at: at(3),
        },
        RouterEvent::WindDownStarted {
            account_id: "business".into(),
            pool_id: "main".into(),
            ends_at: now + 86_400_000,
            wind_down_minutes: 1_440,
            end_source: "canceled",
            restored: false,
            at: at(4),
        },
        // The 5-hour window the probe's head spent, read back under its limit under the same reset.
        RouterEvent::WindowCleared {
            account_id: "business".into(),
            window: "five_hour".into(),
            utilization_before: 1.0,
            utilization: 0.0,
            reset: Some(now + 3_600_000),
            source: phoebis_routing::WindowSource::Poll,
            source_request_id: None,
            at: now,
        },
        RouterEvent::WindowReset {
            account_id: "business".into(),
            window: "seven_day".into(),
            utilization_before: 0.83,
            reset_at: at(5),
            next_reset: Some(at(5) + 7 * 86_400_000),
            observed: "sample",
            restored: false,
            at: at(5),
            plan: Some("max_20x".into()),
            tier: Some("default_claude_max_20x".into()),
        },
        RouterEvent::SlowDownStarted {
            account_id: "business".into(),
            pool_id: "main".into(),
            factor: 0.5,
            stretch_ms: 2_520_000,
            threshold_ms: 1_800_000,
            demand: 0.12,
            reset: Some(at(12) + 5_040_000),
            at: at(12),
        },
        RouterEvent::SlowDownEnded {
            account_id: "business".into(),
            pool_id: "main".into(),
            since: at(12),
            duration_ms: 1_080_000,
            factor_min: 0.35,
            held_ms: 240_000,
            holds: 2,
            at: at(32),
        },
    ];
    // The routing log lists the rows of one instant by their ids, and the mirror writes the router's four rows of this
    // instant on its own task. Waiting for the two cooldowns, the last of the four, keeps all four ahead of the
    // hand-written `window_cleared` at the same instant.
    events_landed(parts, "cooldown_set", "request_id", "r-move", 2).await;
    for event in &routed {
        parts.ledger.record(Record::Event(
            phoebis_ledger::event_of(event).expect("the router's event has a row"),
        ));
    }
    // A round that the Fable reservation fired, as a release up to 0.3.3 stored it, a minute ahead of the projection's
    // round, so the log lists it behind that one. The router writes no such round, so the row goes into the ledger as
    // the ledger stores it. At a 7-day reset two days out, which is the round's own and which no seeded reading holds,
    // the seeded hour's share reads 0.48 of the Fable week, under the Fable room of 0.88, so `FABLE_FACTOR` holds back
    // 0.12, past the 0.1 of room that 0.9 leaves. Five hours of the walked pin's burn reach 0.926, under the ceiling,
    // so no window's test fired. The test names no rate, so the excess is the walked burn and the target is the shed
    // cap's part of it. A mark of the one walked pin would leave no burn unmarked, so the guard keeps it.
    let pin_row = |session_id: &str,
                   model: &str,
                   burn: Value,
                   last_input_tokens: u64,
                   per_rewrite: Value,
                   skip: &str,
                   note: Value| {
        j!({
            "key_id": "desktop",
            "session_id": session_id,
            "agent_id": "main",
            "model": model,
            "cold": true,
            "burn": burn,
            "last_input_tokens": last_input_tokens,
            "dropped_thinking_tokens": null,
            "per_rewrite": per_rewrite,
            "per_drop": null,
            "marked": false,
            "rewrite": null,
            "rewrite_window": null,
            "planned": null,
            "runway_ms": null,
            "skip": skip,
            "note": note,
        })
    };
    let reservation_round = j!({
        "window": "seven_day",
        "utilization": 0.9,
        "projection": 0.926,
        "horizon": at(1) + 18_000_000,
        "ceiling": 1.0,
        "trigger": "fable_reservation",
        "stretch_ms": null,
        "threshold_ms": null,
        "fable_reservation": 0.12,
        "factor": null,
        "unit": "window_share",
        "rewrite_unit": "pro_week",
        "burn_average_seconds": 1_800,
        "shed_cap": 0.2,
        "burn_sum": 0.0052,
        "excess": 0.0052,
        "target": 0.00104,
        "mark_share": 0.1,
        "removed": 0.0,
        "warm_sessions": "when_needed",
        "pins": [
            pin_row("s1", "claude-sonnet-5-5", j!(0.0052), 52_000, j!(1e-7), "last_pin", j!("current")),
            pin_row("s-reserved", "claude-fable-5-1", Value::Null, 0, Value::Null, "fable_model", Value::Null),
        ],
        "marks": [],
        "outcome": "nothing_to_mark",
        "reason": "last_pin",
        "dwell_seconds": 900,
        "dwell_until": at(1) + 900_000,
        "persisted": true,
    });
    parts.ledger.record(Record::Event(EventRecord {
        at: at(1),
        kind: "shedding_round".into(),
        account_id: Some("business".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-sonnet-5-5".into()),
        detail: Some(reservation_round.to_string()),
        pool_id: Some("main".into()),
        agent_id: Some("main".into()),
        request_id: Some("r-failover".into()),
        ..Default::default()
    }));
    parts.ledger.record(phoebis_ledger::poll_backoff(
        &phoebis_oauth::BackoffEdge::Started {
            account_id: "business".into(),
            at: at(6),
            endpoint: "usage",
            reason: "429".into(),
            attempts: 1,
            next_attempt_at: at(6) + 60_000,
            last_clean_at: Some(at(5)),
        },
    ));
    parts.ledger.record(phoebis_ledger::poll_backoff(
        &phoebis_oauth::BackoffEdge::Ended {
            account_id: "business".into(),
            at: at(8),
            since: at(6),
            attempts: 2,
            resumed_at: at(8),
            cause: phoebis_oauth::BackoffEndCause::CleanPoll,
        },
    ));
    // The ledger's hook writes a run's end only after its start, so the run the plan-ended pause closes opens here.
    parts.ledger.record(phoebis_ledger::poll_backoff(
        &phoebis_oauth::BackoffEdge::Started {
            account_id: "business".into(),
            at: at(1),
            endpoint: "usage",
            reason: "429".into(),
            attempts: 1,
            next_attempt_at: at(1) + 30_000,
            last_clean_at: Some(at(0)),
        },
    ));
    // The plan-ended pause closes a run at the flag's instant, so this close shares the `plan_ended` row's minute.
    parts.ledger.record(phoebis_ledger::poll_backoff(
        &phoebis_oauth::BackoffEdge::Ended {
            account_id: "business".into(),
            at: at(2),
            since: at(1),
            attempts: 1,
            resumed_at: at(2),
            cause: phoebis_oauth::BackoffEndCause::PlanEnded,
        },
    ));
    parts.ledger.record(phoebis_ledger::poll_failed(
        "business",
        at(4),
        &phoebis_oauth::PollFault {
            endpoint: "usage",
            status: Some(503),
            text: "usage request rejected with status 503".into(),
        },
    ));
    let profile = |organization_type: &str, rate_limit_tier: &str, subscription_status: &str| {
        j!({ "organization": {
            "organization_type": organization_type,
            "rate_limit_tier": rate_limit_tier,
            "subscription_status": subscription_status,
        }})
    };
    parts.ledger.record(phoebis_ledger::plan_ended(
        "business",
        at(2),
        "usage_403",
        &profile("claude_free", "default_claude_ai", "canceled"),
    ));
    parts.ledger.record(phoebis_ledger::plan_restored(
        "business",
        at(3),
        "profile",
        &profile("claude_max", "default_claude_max_5x", "active"),
    ));
    parts
        .ledger
        .on_catalog_change(&phoebis_relay::CatalogChange {
            account_id: "business".into(),
            added: vec!["claude-sonnet-5-5".into()],
            removed: vec!["claude-sonnet-4-5".into()],
            count: 12,
            at: at(9),
        });
    let written = |minute: i64, kind: &str| EventRecord {
        at: at(minute),
        kind: kind.into(),
        account_id: Some("business".into()),
        ..Default::default()
    };
    for event in [
        EventRecord {
            pool_id: Some("main".into()),
            request_id: Some("r-failover".into()),
            detail: Some(
                j!({ "period": "month", "budget_usd": 30.0, "spent_usd": 30.4, "period_end": now + 86_400_000, "source_request_id": "r-failover" })
                    .to_string(),
            ),
            ..written(10, "budget_reached")
        },
        EventRecord {
            pool_id: Some("main".into()),
            detail: Some(
                j!({ "period": "day", "previous_spent_usd": 4.2, "period_start": at(11) }).to_string(),
            ),
            ..written(11, "budget_period_ended")
        },
        EventRecord {
            account_id: None,
            request_id: Some("r-gap".into()),
            detail: Some(j!({ "request_id": "r-gap", "reason": "chunk_skipped" }).to_string()),
            ..written(12, "ledger_gap")
        },
        EventRecord {
            detail: Some(
                j!({ "from": "ready", "to": "reauth_required", "cause": "refresh_failed", "detail": null }).to_string(),
            ),
            ..written(13, "account_state_changed")
        },
        EventRecord {
            detail: Some(
                j!({ "until": now + 3_600_000, "access_expires_at": now + 3_600_000, "refresh_expires_at": null })
                    .to_string(),
            ),
            ..written(14, "refresh_succeeded")
        },
        EventRecord {
            detail: Some(
                j!({ "cause": "invalid_grant", "error": "refresh rejected with status 400 (invalid_grant)" })
                    .to_string(),
            ),
            ..written(15, "refresh_failed")
        },
        EventRecord {
            detail: Some(
                j!({ "cause": "refresh_response_lost", "error": "refresh response lost: the token endpoint did not answer" })
                    .to_string(),
            ),
            ..written(16, "refresh_uncertain")
        },
        EventRecord {
            account_id: None,
            actor: Some("admin".into()),
            pool_id: Some("main".into()),
            detail: Some(
                j!({ "kind": "pool_updated", "target": "main", "diff": {
                    "in_flight_cap": { "from": 16, "to": 1 },
                    "keepalive.max_idle_seconds": { "from": 3600, "to": 86400 },
                } })
                .to_string(),
            ),
            ..written(17, "registry_changed")
        },
    ] {
        parts.ledger.record(Record::Event(event));
    }
    // A use of `business`'s first reset through the route, whose task writes the row of the kind and polls the
    // account, at the capture's instant.
    parts.up.set_rule_after(
        0,
        common::CLAIM_PATH,
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"result":"reset","resets_left":0,"cleared":["seven_day_overage_included"]}"#
                .to_vec(),
        },
    );
    let used_route = "/admin/accounts/business/limit-resets/rg-business-1/use";
    let response = post(app, used_route, "", Some(cookie)).await;
    assert_eq!(response.status(), 200, "the limit reset use answers");
    // The path names the function, which a story's local binding of the same name shadows here.
    crate::hold(
        planted,
        "account_limit_reset_use",
        &format!("POST {used_route}"),
        json(response).await,
    );

    // A Pace pick between the two members of `stand-by`, one tier with a week's reading on `reset-cooldown` alone, so
    // the row names the runner-up beside the score. Then a fast request on one of them after a credits reading that
    // stops fast mode there, answered as the credits' exhaustion with its reason.
    let kiosk_generation = parts.store.api_key("kiosk").unwrap().unwrap().created_at;
    // `reset-cooldown`'s week reads half used, so the two scores part: `r-pick` stands on `reset-cooldown` with
    // `reset-used` as the runner-up, where an even score would leave the order to the tie's draw.
    parts
        .router
        .report(Report::Sample {
            account_id: "reset-cooldown".into(),
            sample: phoebis_routing::UtilizationSample {
                observed_at: now,
                ..Default::default()
            }
            .with(
                phoebis_routing::SEVEN_DAY,
                phoebis_routing::WindowReading {
                    utilization: 0.5,
                    reset: Some(now + 3 * 86_400_000),
                    observed_at: now,
                    source: phoebis_routing::WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: parts
                .router
                .snapshot()
                .account("reset-cooldown")
                .expect("the reset-cooldown account is in the snapshot")
                .incarnation,
            source_request_id: None,
        })
        .await;
    let kiosk_request = |request_id: &str, fast: bool, only: Option<&str>| {
        let snapshot = parts.router.snapshot();
        let kiosk_row = snapshot
            .key("kiosk")
            .expect("the kiosk key is in the snapshot")
            .clone();
        let lane = if fast { "fast" } else { "standard" };
        SelectRequest {
            key_id: "kiosk".into(),
            key_generation: kiosk_generation,
            candidates: phoebis_routing::resolve(
                &snapshot,
                &kiosk_row,
                "claude-sonnet-5",
                "claude-sonnet-5",
            )
            .expect("the stand-by pool allows claude-sonnet-5")
            .into_iter()
            .filter(|c| only.is_none_or(|account| c.account_id == account))
            .collect(),
            lane: lane_key("claude-sonnet-5", lane, "none", "-"),
            fast,
            ..asked(parts, key_generation, request_id, 1, None)
        }
    };
    let picked = parts
        .router
        .select(kiosk_request("r-pick", false, None))
        .await
        .unwrap();
    assert!(
        matches!(&picked.result, SelectResult::Selected(_)),
        "a member of stand-by answers the pick, not {:?}",
        picked.result
    );
    drop(picked);
    events_landed(parts, "pin_created", "session_id", "s-r-pick", 1).await;
    let used = parts
        .router
        .snapshot()
        .account("reset-used")
        .expect("the reset-used account is in the snapshot")
        .incarnation;
    parts
        .router
        .report(Report::Credits {
            account_id: "reset-used".into(),
            state: phoebis_routing::CreditsState {
                enabled: false,
                disabled_reason: Some("out_of_credits".into()),
                utilization: Some(1.0),
                observed_at: now,
                incarnation: used,
            },
            incarnation: used,
        })
        .await;
    events_landed(parts, "fast_credits_changed", "account_id", "reset-used", 1).await;
    let fast = parts
        .router
        .select(kiosk_request("r-credits-fast", true, Some("reset-used")))
        .await
        .unwrap();
    assert!(
        matches!(
            &fast.result,
            SelectResult::Exhausted(phoebis_routing::Exhaustion::FastCredits { .. })
        ),
        "the fast request meets the credits' refusal, not {:?}",
        fast.result
    );
    drop(fast);
    // The capture's wait on the routing log reads the set of decision kinds, which an earlier exhausted row fills, so
    // it could read the hour before the router's write of this decision lands.
    fake_upstream::wait_for(Duration::from_secs(5), || {
        let rows = parts
            .db
            .read_blocking(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM decisions WHERE request_id = ?1",
                    ["r-credits-fast"],
                    |r| r.get::<_, i64>(0),
                )?)
            })
            .unwrap();
        (rows > 0).then_some(())
    })
    .await;

    // The start row lands last, a minute past the capture's instant on a clock stepped by the same minute, so the
    // writer dates its `down_since` from the newest row seeded before it. A story added later lands above this seed.
    common::step(parts, Duration::from_secs(60));
    parts.ledger.record(Record::RouterStarted {
        version: "0.0.0-fixture".into(),
        counts: phoebis_routing::LoadCounts {
            pins: 3,
            windows: 2,
            affinity_entries: 5,
            shed_marks: 2,
            shed_rounds_stale: 1,
        },
        at: now + 60_000,
    });
}
