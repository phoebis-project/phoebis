//! Pricing, settings, system, quota, traffic, and sessions.
mod common;
use std::time::Duration;

use common::{delete, get, json, login, post, wait_json};
use fake_upstream::{stays_for, wait_for};
use phoebis_ledger::{AttemptRecord, EventRecord, ParkedRecord, Record, RequestRecord};
use phoebis_store::{
    AccountKind, AccountRow, AccountState, Cancellation, PinMark, ShedStamp, StateCause,
};

const HOUR: i64 = 3_600_000;
/// The anchor tier of both cost models the rigs load, whose entry of a burn point's map a reader with no week reads.
const PRO: &str = "default_claude_ai";

fn record(id: &str, at: i64, model: &str, session: &str) -> Record {
    record_at(id, at, model, session, 0)
}

/// `key_generation` matters only to a caller that also plants a pin: the sessions view groups a request row
/// under it, and a row left at the default of 0 never joins a pin under the key's real generation.
fn record_at(id: &str, at: i64, model: &str, session: &str, key_generation: i64) -> Record {
    Record::Request {
        request: RequestRecord {
            id: id.into(),
            received_at: at,
            finished_at: Some(at + 500),
            key_id: Some("desktop".into()),
            key_generation,
            pool_id: Some("main".into()),
            session_id: Some(session.into()),
            model: model.into(),
            canonical_model: model.into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: id.into(),
            attempt: 1,
            account_id: "business".into(),
            account_kind: AccountKind::Oauth,
            started_at: at,
            outcome: "succeeded".into(),
            input_tokens: Some(1_000),
            output_tokens: Some(100),
            ..Default::default()
        }],
        bodies: None,
    }
}

fn close_to(got: &serde_json::Value, want: f64) -> bool {
    got.as_f64()
        .is_some_and(|got| (got - want).abs() <= 1e-12 + want.abs() * 1e-9)
}

/// A JSON object's keys as the body orders them; comparing two `Value`s ignores the order.
fn keys_in_order(object: &serde_json::Value) -> Vec<&str> {
    object
        .as_object()
        .map(|members| members.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn settings_and_system_show_effective_values_ledger_health_and_gaps_without_secrets() {
    // The second entry moves past the clock, so the model holds one entry in force and one ahead of it.
    let loaded = phoebis_ledger::test_tables::tables(
        phoebis_ledger::CostRevisions::from_yaml(
            &phoebis_ledger::test_tables::SUBSCRIPTION_COSTS.replacen(
                "  - effective: 2026-02-01\n",
                "  - effective: 2099-01-01\n",
                1,
            ),
        )
        .unwrap(),
    );
    // Two day counts apart, so each member reads its own key's figure.
    let parts = common::admin_parts_full_retained_costed(
        phoebis_ledger::LedgerConfig {
            retention_days: 400,
            rollup_retention_days: 500,
            ..phoebis_ledger::LedgerConfig::default()
        },
        loaded.clone(),
    )
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let settings = json(get(&parts.app, "/admin/settings", Some(&cookie)).await).await;
    let keys_of = |member: &serde_json::Value| {
        let mut keys: Vec<String> = member
            .as_object()
            .map(|body| body.keys().cloned().collect())
            .unwrap_or_default();
        keys.sort();
        keys
    };
    let mut members: Vec<(String, Vec<String>)> = settings
        .as_object()
        .map(|top| {
            top.iter()
                .map(|(name, body)| (name.clone(), keys_of(body)))
                .collect()
        })
        .unwrap_or_default();
    members.sort();
    let expected: Vec<(String, Vec<String>)> = [
        ("about", &["build", "profile", "version"][..]),
        ("access", &["admin_configured"]),
        (
            "api_prices",
            &["content", "effective", "revisions", "source"],
        ),
        ("features", &[]),
        ("listeners", &["metrics", "proxy", "proxy_tls"]),
        (
            "retention",
            &[
                "body_capture_max_hours",
                "retention_days",
                "rollup_retention_days",
            ],
        ),
        (
            "sessions",
            &["expire_after_seconds", "non_companion_idle_seconds"],
        ),
        (
            "storage",
            &[
                "api_prices_path",
                "ledger_path",
                "path",
                "subscription_costs_path",
            ],
        ),
        (
            "subscription_costs",
            &["content", "effective", "revisions", "source", "unit"],
        ),
        ("usage", &["limit_reset_warning_days"]),
    ]
    .iter()
    .map(|(name, keys)| {
        (
            name.to_string(),
            keys.iter().map(|key| key.to_string()).collect(),
        )
    })
    .collect();
    assert_eq!(
        members, expected,
        "the route answers what the console reads and no other member: {settings}"
    );
    assert_eq!(
        (
            settings["retention"]["body_capture_max_hours"].as_u64(),
            settings["sessions"]["expire_after_seconds"].as_u64(),
            settings["sessions"]["non_companion_idle_seconds"].as_u64(),
            settings["listeners"]["metrics"].as_str(),
            settings["listeners"]["proxy_tls"].as_bool(),
        ),
        (
            Some(72),
            Some(86_400),
            Some(3_600),
            Some("127.0.0.1:9464"),
            Some(false)
        )
    );
    assert_eq!(
        (
            settings["retention"]["retention_days"].as_u64(),
            settings["retention"]["rollup_retention_days"].as_u64(),
        ),
        (Some(400), Some(500)),
        "the two day counts the rig's ledger runs under, each under its own key"
    );
    let revisions = phoebis_ledger::PriceRevisions::shipped();
    let shipped = revisions.in_force(common::NOW);
    let prices = &settings["api_prices"];
    assert_eq!(
        (&prices["source"], &prices["effective"]),
        (
            &serde_json::json!("shipped"),
            &serde_json::json!(shipped.effective)
        )
    );
    assert_eq!(
        prices["content"],
        serde_json::json!({"effective": shipped.effective, "models": shipped.models}),
        "the echo answers the price table the harness loaded, key for key"
    );
    assert_eq!(
        keys_in_order(&prices["content"]["models"]),
        shipped
            .models
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        "in the file's order"
    );
    let cost_model = loaded.revisions.in_force(common::NOW);
    let costs = &settings["subscription_costs"];
    assert_eq!(
        (&costs["source"], &costs["effective"]),
        (
            &serde_json::json!(loaded.source),
            &serde_json::json!(cost_model.effective)
        )
    );
    assert_eq!(
        costs["content"],
        serde_json::to_value(cost_model).unwrap(),
        "the echo answers the cost model the harness loaded, key for key"
    );
    assert_eq!(
        keys_in_order(&costs["content"]["model_weight"]),
        cost_model
            .model_weight
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        "in the file's order"
    );
    assert_eq!(
        prices["revisions"],
        serde_json::Value::Array(
            revisions
                .iter()
                .map(|table| serde_json::json!({
                    "effective": table.effective,
                    "content": {"effective": table.effective, "models": table.models},
                }))
                .collect()
        ),
        "every revision the price list holds, ascending by date, each in the shape of `content`"
    );
    assert_eq!(
        costs["revisions"],
        serde_json::Value::Array(
            loaded
                .revisions
                .iter()
                .map(|entry| serde_json::json!({
                    "effective": entry.effective,
                    "content": serde_json::to_value(entry).unwrap(),
                }))
                .collect()
        ),
        "every revision of the cost model, ascending by date, each in the shape of `content`"
    );
    assert_eq!(
        (
            prices["revisions"].as_array().map(Vec::len),
            costs["revisions"].as_array().map(Vec::len),
        ),
        (Some(revisions.len()), Some(loaded.revisions.len())),
        "one entry per revision of each file"
    );
    assert_eq!(
        (settings.get("pricing"), settings.get("plan_tables")),
        (None, None),
        "each table answers under its file's name alone"
    );
    let pricing = json(get(&parts.app, "/admin/pricing", Some(&cookie)).await).await;
    assert_eq!(
        pricing,
        serde_json::json!({
            "api_prices": settings["api_prices"],
            "subscription_costs": settings["subscription_costs"],
        }),
        "the price route answers both envelopes the settings echo carries"
    );
    assert!(
        pricing["api_prices"].get("path").is_none()
            && pricing["subscription_costs"].get("path").is_none(),
        "the paths are the settings echo's and the system document's: {pricing}"
    );
    let text = settings.to_string();
    assert!(
        !text.contains("admin-secret") && !text.contains("secret_env"),
        "no secret and no secret's variable name"
    );
    parts
        .db
        .insert_event(&phoebis_ledger::EventRecord {
            at: common::NOW - HOUR,
            kind: "ledger_gap".into(),
            detail: Some(r#"{"dropped":7}"#.into()),
            ..Default::default()
        })
        .unwrap();
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    let api_prices = &system["pricing"]["api_prices"];
    assert_eq!(
        (
            &api_prices["path"],
            &api_prices["source"],
            &api_prices["effective"],
            &api_prices["revisions"],
            &system["pricing"]["subscription_costs"]
        ),
        (
            &serde_json::json!(null),
            &serde_json::json!("shipped"),
            &serde_json::json!(shipped.effective),
            &serde_json::json!(revisions.len()),
            &serde_json::json!({
                "path": null, "source": "test", "effective": "2026-01-01", "revisions": 2, "next": "2099-01-01",
            })
        ),
        "the harness configures neither path, the price list is the shipped one, and the cost model is the \
         case's own, whose second entry lies ahead of the clock: {system}"
    );
    let stored = parts.db.schema_version().await.unwrap();
    assert_eq!(
        (
            system["ledger"]["schema_version"].as_u64(),
            system["ledger"]["dropped"].as_u64(),
            system["ledger"]["channel_depth"].as_u64()
        ),
        (Some(u64::from(stored)), Some(0), Some(4_096)),
        "the ledger reports the version its file holds, no dropped record and the channel depth it is built with"
    );
    assert_eq!(
        (
            system["ledger"]["cache_map_orphans"].as_u64(),
            system["ledger"]["mirror_lagged"].as_u64()
        ),
        (Some(0), Some(0)),
        "every decision stored leaves no orphaned cache map, and a mirror that kept up missed nothing: {system}"
    );
    assert_eq!(
        (
            system["ledger"]["queued"].as_u64(),
            system["ledger"]["behind"].as_bool(),
            system["ledger"]["behind_refusals"].as_u64()
        ),
        (Some(0), Some(false), Some(0)),
        "a writer that keeps up holds nothing back and has refused nothing: {system}"
    );
    assert_eq!(
        (
            system["ledger"]["degraded"].as_bool(),
            system["ledger"]["retrying"].as_u64(),
            system["ledger"]["parked_priced"].as_u64()
        ),
        (Some(false), Some(0), Some(0)),
        "a ledger that lands every batch is current, retries nothing and parks nothing: {system}"
    );
    assert_eq!(
        system["ledger"]["last_gap_at"],
        serde_json::Value::Null,
        "the gap row above went in past the writer, which has stamped no gap of its own since the start: {system}"
    );
    assert_eq!(system["router"]["command_depth"].as_u64(), Some(4_096));
    // A write in flight reads `depth` 1 for an instant, so the idle figures are waited for.
    wait_json(&parts.app, "/admin/system", &cookie, |system| {
        system["router"]["queued"].as_u64() == Some(0)
            && system["router"]["writer"]
                == serde_json::json!({
                    "depth": 0,
                    "deferred": 0,
                    "degraded": false,
                    "failed_batches": 0,
                })
    })
    .await;
    let dropped = system["router"]["dropped_reports"].as_object().unwrap();
    assert_eq!(
        dropped.keys().map(String::as_str).collect::<Vec<_>>(),
        [
            "account_state",
            "accounting",
            "affinity",
            "agent_ended",
            "cooldown",
            "credits",
            "ended",
            "head",
            "keepalive_stop",
            "member_spend",
            "organization",
            "overage",
            "pin_invalidated",
            "pin_released",
            "pin_renewed",
            "sample",
            "spend_head",
            "usage",
        ],
        "every kind of routing report, in name order"
    );
    assert!(
        dropped.values().all(|n| n.as_u64() == Some(0)),
        "nothing refused by a router that kept up: {dropped:?}"
    );
    assert_eq!(system["gaps"][0]["detail"]["dropped"].as_u64(), Some(7));
    assert!(system["bus"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b["subscriber"] == "ledger" && b["dropped"].as_u64() == Some(0)));
    assert_eq!(system["storage_ok"], true);
    assert_eq!(
        (&system["ready"], &system["dead"]),
        (&serde_json::json!(true), &serde_json::json!([])),
        "the harness's router task, ledger consumer and store are all alive"
    );
}

#[tokio::test]
async fn a_price_file_with_an_entry_dated_ahead_names_it_as_next_and_lists_it_beside_the_one_in_force(
) {
    // The file lists its later entry first, so the route's ascending order is the loader's, not the file's.
    let prices = phoebis_ledger::PriceRevisions::from_yaml(
        "revisions:\n  - effective: 2099-01-01\n    models:\n      claude-sonnet-5: {input: 3, cache_write_5m: 3, \
         cache_write_1h: 3, cache_read: 3, output: 3}\n  - effective: 2026-01-01\n    models:\n      \
         claude-sonnet-5: {input: 2, cache_write_5m: 2, cache_write_1h: 2, cache_read: 2, output: 2}\n",
        "file",
    )
    .unwrap();
    let parts = common::admin_parts_full_priced(prices.clone()).await;
    let cookie = login(&parts.app, "admin-secret").await;
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(
        (
            &system["pricing"]["api_prices"]["effective"],
            &system["pricing"]["api_prices"]["revisions"],
            &system["pricing"]["api_prices"]["next"],
        ),
        (
            &serde_json::json!("2026-01-01"),
            &serde_json::json!(prices.len()),
            &serde_json::json!("2099-01-01"),
        ),
        "the entry the clock has not reached is the next one, and the one before it stays in force: {system}"
    );
    let pricing = json(get(&parts.app, "/admin/pricing", Some(&cookie)).await).await;
    let dates: Vec<&str> = pricing["api_prices"]["revisions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["effective"].as_str().unwrap())
        .collect();
    assert_eq!(
        (dates, &pricing["api_prices"]["effective"]),
        (
            vec!["2026-01-01", "2099-01-01"],
            &serde_json::json!("2026-01-01")
        ),
        "the price route answers the pending entry beside the one in force: {pricing}"
    );
}

#[tokio::test]
async fn the_settings_answer_reads_proxy_tls_true_where_the_proxy_listener_terminates_tls() {
    let (app, _up) = common::admin_app_tls().await;
    let cookie = login(&app, "admin-secret").await;
    let settings = json(get(&app, "/admin/settings", Some(&cookie)).await).await;
    assert_eq!(
        settings["listeners"]["proxy_tls"].as_bool(),
        Some(true),
        "{settings}"
    );
}

#[tokio::test]
async fn a_stopped_ledger_reads_not_ready_on_the_system_document() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts.ledger.clone().shutdown().await.unwrap();
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(
        (&system["ready"], &system["dead"], &system["storage_ok"]),
        (
            &serde_json::json!(false),
            &serde_json::json!(["ledger"]),
            &serde_json::json!(true)
        ),
        "the writer closed its channel while the router task and the store still answer: {system}"
    );
}

/// A batch the file refuses holds the ledger degraded under retry, and a parked record counts until a start lands it:
/// the system document reads all three away from their idle values.
#[tokio::test]
async fn the_system_document_reads_a_degraded_ledger_its_retry_and_its_parked_records() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    common::park_unreadable(&parts.db, "main", "business", common::NOW);
    parts
        .db
        .write(|c| {
            c.execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON requests BEGIN SELECT RAISE(ABORT, 'refused by test'); END;",
            )?;
            Ok(())
        })
        .unwrap();
    parts
        .ledger
        .record(record("r1", common::NOW, "claude-sonnet-5", "s1"));
    let system = wait_json(&parts.app, "/admin/system", &cookie, |system| {
        system["ledger"]["retrying"].as_u64() == Some(1)
    })
    .await;
    assert_eq!(
        (
            system["ledger"]["degraded"].as_bool(),
            system["ledger"]["retrying"].as_u64(),
            system["ledger"]["parked_priced"].as_u64()
        ),
        (Some(true), Some(1), Some(1)),
        "{system}"
    );
    assert_eq!(
        (
            system["ledger"]["write_retries"].as_u64(),
            system["ledger"]["write_failures"].as_u64()
        ),
        (Some(1), Some(0)),
        "the refused try is a retry whose records the writer keeps, so no batch is lost: {system}"
    );
}

/// A full channel drops what does not fit, and the writer's gap for it dates the system document's `last_gap_at`.
#[tokio::test]
async fn the_system_document_answers_the_instant_of_a_gap_the_writer_recorded() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    // A long transaction on the writer connection holds the writer, so the channel fills.
    let db = parts.db.clone();
    let (held_tx, held_rx) = tokio::sync::oneshot::channel::<()>();
    let (hold_tx, hold_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        db.write(|_| {
            held_tx.send(()).unwrap();
            hold_rx.recv().unwrap();
            Ok(())
        })
        .unwrap()
    });
    held_rx.await.unwrap();
    for _ in 0..phoebis_ledger::CHANNEL_DEPTH + 100 {
        parts.ledger.record(Record::Event(EventRecord {
            at: common::NOW,
            kind: "cooldown_set".into(),
            ..Default::default()
        }));
    }
    hold_tx.send(()).unwrap();
    holder.join().unwrap();
    let system = wait_json(&parts.app, "/admin/system", &cookie, |system| {
        system["ledger"]["gaps"]
            .as_u64()
            .is_some_and(|gaps| gaps > 0)
    })
    .await;
    assert_eq!(
        system["ledger"]["last_gap_at"].as_i64(),
        Some(common::NOW),
        "the clock never moved, so the gap reads the rig's instant: {system}"
    );
}

/// `POST` with the admin secret as a bearer and no cookie, the admin client's own call.
async fn post_bearer(
    app: &axum::Router,
    path: &str,
    bearer: &str,
) -> axum::http::Response<axum::body::Body> {
    use tower::ServiceExt;
    app.clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {bearer}"))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn the_replay_route_answers_the_counts_on_an_empty_table() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let replayed = post(&parts.app, "/admin/ledger/parked/replay", "", Some(&cookie)).await;
    assert_eq!(replayed.status(), 200);
    assert_eq!(
        json(replayed).await,
        serde_json::json!({"landed": 0, "remaining": 0})
    );
    let scripted = post_bearer(&parts.app, "/admin/ledger/parked/replay", "admin-secret").await;
    assert_eq!(scripted.status(), 200);
    assert_eq!(
        json(scripted).await,
        serde_json::json!({"landed": 0, "remaining": 0})
    );
    let anonymous = post(&parts.app, "/admin/ledger/parked/replay", "", None).await;
    assert_eq!(anonymous.status(), 401);
}

/// A parked row the replay tries and cannot land stays in the table with the error it met this time, and the answer
/// and the system document count it.
#[tokio::test]
async fn the_replay_route_counts_a_row_it_could_not_land_as_remaining() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    common::park_unreadable(&parts.db, "main", "business", common::NOW);
    let replayed = post(&parts.app, "/admin/ledger/parked/replay", "", Some(&cookie)).await;
    assert_eq!(replayed.status(), 200);
    assert_eq!(
        json(replayed).await,
        serde_json::json!({"landed": 0, "remaining": 1})
    );
    let error = parts
        .db
        .read(|c| {
            Ok(c.query_row("SELECT error FROM parked_records", [], |r| {
                r.get::<_, String>(0)
            })?)
        })
        .await
        .unwrap();
    assert_ne!(
        error, "refused by test",
        "the replay tried the row and kept the error it met"
    );
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(
        system["ledger"]["parked_priced"].as_u64(),
        Some(1),
        "{system}"
    );
}

/// A pass that could not read the parked rows never ran, so it is a failure rather than an answer of nothing landed
/// and every row kept: a caller reading the counts would stop retrying.
#[tokio::test]
async fn the_replay_route_answers_500_when_the_parked_rows_cannot_be_read() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    common::park_unreadable(&parts.db, "main", "business", common::NOW);
    // The row read names the column; the count the answer would carry does not, so it still reads.
    parts
        .db
        .write(|c| {
            c.execute_batch("ALTER TABLE parked_records RENAME COLUMN record TO record_held;")?;
            Ok(())
        })
        .unwrap();
    let replayed = post(&parts.app, "/admin/ledger/parked/replay", "", Some(&cookie)).await;
    assert_eq!(replayed.status(), 500);
}

/// A ledger the list cannot read answers the 500 that the API document states. The mapper keeps the caller's 400 for a
/// range's refusal alone.
#[tokio::test]
async fn the_request_list_answers_500_when_the_ledger_cannot_be_read() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    // The list's statement selects the column and orders its rows by it.
    parts
        .db
        .write(|c| {
            c.execute_batch("ALTER TABLE requests RENAME COLUMN received_at TO received_held;")?;
            Ok(())
        })
        .unwrap();
    let listed = get(&parts.app, "/admin/requests", Some(&cookie)).await;
    assert_eq!(listed.status(), 500);
}

#[tokio::test]
async fn the_replay_route_answers_500_once_the_ledger_writer_has_stopped() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts.ledger.clone().shutdown().await.unwrap();
    let replayed = post(&parts.app, "/admin/ledger/parked/replay", "", Some(&cookie)).await;
    assert_eq!(replayed.status(), 500);
}

/// Parks a priced record the writer can land, once its start-up pass is behind it: a replay answers from the writer's
/// loop alone, which starts after the pass, so the pass cannot take the row before the case asks.
async fn park_landable(parts: &common::Full, cookie: &str) {
    let replayed = post(&parts.app, "/admin/ledger/parked/replay", "", Some(cookie)).await;
    assert_eq!(
        json(replayed).await,
        serde_json::json!({"landed": 0, "remaining": 0})
    );
    let Record::Request {
        request, attempts, ..
    } = record("parked", common::NOW, "claude-sonnet-5", "s1")
    else {
        unreachable!("`record` builds a request")
    };
    let parked = serde_json::to_string(&ParkedRecord { request, attempts }).unwrap();
    parts
        .db
        .write(|c| {
            c.execute(
                "INSERT INTO parked_records (parked_at, last_tried_at, request_id, pool_id, account_id, record, error) \
                 VALUES (?1, ?1, 'parked', 'main', 'business', ?2, 'refused by test')",
                rusqlite::params![common::NOW, parked],
            )?;
            Ok(())
        })
        .unwrap();
}

/// The request the writer is held on, as `record` builds it.
fn held() -> (RequestRecord, Vec<AttemptRecord>) {
    let Record::Request {
        request, attempts, ..
    } = record("held", common::NOW, "claude-sonnet-5", "s1")
    else {
        unreachable!("`record` builds a request")
    };
    (request, attempts)
}

/// The replay route called on a task, so the case can step the clock while it waits.
fn replay_on_a_task(
    parts: &common::Full,
    cookie: &str,
) -> tokio::task::JoinHandle<axum::http::Response<axum::body::Body>> {
    let (app, cookie) = (parts.app.clone(), cookie.to_string());
    tokio::spawn(async move { post(&app, "/admin/ledger/parked/replay", "", Some(&cookie)).await })
}

/// The route waits its bound on the ledger's clock for the writer's turn. A writer still holding a batch past it is
/// answered `503`, and the replay the route gave up on never runs, so the replay after the writer is freed lands the
/// row.
#[tokio::test]
async fn the_replay_route_answers_503_after_its_bound_while_the_writer_is_held_and_replays_nothing()
{
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    park_landable(&parts, &cookie).await;
    let (request, attempts) = held();
    common::hold_the_writer(&parts, request, attempts).await;
    let asked = replay_on_a_task(&parts, &cookie);
    stays_for(Duration::from_millis(400), || !asked.is_finished()).await;
    common::step_past_replay_bound(&parts);
    let refused = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("the route answers once its bound passed")
        .unwrap();
    assert_eq!(refused.status(), 503);
    assert_eq!(
        json(refused).await,
        serde_json::json!({"error": "the ledger writer is held, try again"})
    );
    common::free_the_writer(&parts).await;
    // The control channel is read in order, so the message given up on reaches the writer ahead of this one: a landed
    // row here means the first never ran.
    let replayed = post(&parts.app, "/admin/ledger/parked/replay", "", Some(&cookie)).await;
    assert_eq!(replayed.status(), 200);
    assert_eq!(
        json(replayed).await,
        serde_json::json!({"landed": 1, "remaining": 0})
    );
}

/// A replay the writer took inside the bound answers its counts, even when the clock passed the bound before the
/// route's answer is read.
#[tokio::test]
async fn the_replay_route_answers_200_for_a_replay_the_writer_claimed_inside_the_bound() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    park_landable(&parts, &cookie).await;
    let (request, attempts) = held();
    common::hold_the_writer(&parts, request, attempts).await;
    let asked = replay_on_a_task(&parts, &cookie);
    stays_for(Duration::from_millis(400), || !asked.is_finished()).await;
    parts.db.free_the_disk();
    common::step(&parts, Duration::from_secs(15));
    let landed = || {
        parts
            .db
            .write(|c| {
                Ok(c.query_row("SELECT COUNT(*) FROM parked_records", [], |r| {
                    r.get::<_, i64>(0)
                })?)
            })
            .unwrap()
            == 0
    };
    wait_for(Duration::from_secs(5), || landed().then_some(())).await;
    common::step(&parts, Duration::from_secs(16));
    let answered = tokio::time::timeout(Duration::from_secs(5), asked)
        .await
        .expect("the claimed replay answers")
        .unwrap();
    assert_eq!(answered.status(), 200);
    assert_eq!(
        json(answered).await,
        serde_json::json!({"landed": 1, "remaining": 0})
    );
}

#[tokio::test]
async fn a_store_whose_read_fails_reads_not_ready_on_the_system_document_until_it_answers_again() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts.store.debug_fail_next_schema_version();
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(
        (&system["ready"], &system["dead"], &system["storage_ok"]),
        (
            &serde_json::json!(false),
            &serde_json::json!(["store"]),
            &serde_json::json!(false)
        ),
        "the store's read failed while the ledger and the router task still answer: {system}"
    );
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(
        (&system["ready"], &system["dead"], &system["storage_ok"]),
        (
            &serde_json::json!(true),
            &serde_json::json!([]),
            &serde_json::json!(true)
        ),
        "each answer reads the store afresh, so the next one is ready again: {system}"
    );
}

#[tokio::test]
async fn readiness_reads_the_ledger_dead_once_its_assembler_panicked_while_its_writer_takes_records(
) {
    let parts = common::admin_parts_full().await;
    let readiness = phoebis_admin::Readiness {
        ledger: parts.ledger.clone(),
        router: parts.router.clone(),
        store: parts.store.clone(),
    };
    assert_eq!(
        readiness.dead(),
        Vec::<&str>::new(),
        "the harness's ledger with its assembler running"
    );
    let (_, assembler) = parts
        .bus
        .stats()
        .into_iter()
        .find(|(name, _)| *name == "ledger")
        .expect("the ledger subscribes to the harness's bus");
    // The count the bus's subscriber task keeps when the assembler panics, while the writer's channel stays open.
    assembler
        .panics
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        readiness.dead(),
        vec!["ledger"],
        "a ledger whose assembler panicked, its writer still taking records"
    );
}

#[tokio::test]
async fn the_price_routes_answer_the_fast_cells_beside_the_standard_ones() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let settings = json(get(&parts.app, "/admin/settings", Some(&cookie)).await).await;
    let pricing = json(get(&parts.app, "/admin/pricing", Some(&cookie)).await).await;
    let costs = json(get(&parts.app, "/admin/sessions/costs", Some(&cookie)).await).await;
    // Picked by what they carry, so the test survives a price update that moves fast mode to another model.
    let revisions = phoebis_ledger::PriceRevisions::shipped();
    let shipped = revisions.in_force(common::NOW);
    let (fast_model, fast_row) = shipped
        .models
        .iter()
        .find(|(_, row)| row.fast.is_some())
        .expect("a shipped row serves fast mode");
    let (plain_model, plain_row) = shipped
        .models
        .iter()
        .find(|(_, row)| row.fast.is_none())
        .expect("a shipped row serves no fast mode");
    let fast = fast_row.fast.as_ref().unwrap();
    assert_eq!(
        (costs.get("version"), &costs["effective"]),
        (None, &serde_json::json!(shipped.effective)),
        "sessions/costs names the date of the revision in force and no version: {costs}"
    );
    for (route, models) in [
        ("settings", &settings["api_prices"]["content"]["models"]),
        ("pricing", &pricing["api_prices"]["content"]["models"]),
    ] {
        assert_eq!(
            models[fast_model],
            serde_json::to_value(fast_row).unwrap(),
            "{route}: a model that serves fast mode answers its standard and its five fast cells under the file's names"
        );
        assert_eq!(
            models[plain_model],
            serde_json::to_value(plain_row).unwrap(),
            "{route}: a model without them answers its standard cells alone"
        );
        assert!(
            models[plain_model].get("fast").is_none(),
            "{route}: as its file row carries no fast member: {models}"
        );
    }
    let row = |model: &str| {
        costs["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model"] == model)
            .cloned()
            .unwrap_or_else(|| panic!("sessions/costs lists {model}: {costs}"))
    };
    let fast_model_costs = row(fast_model);
    assert_eq!(
        (
            &fast_model_costs["input_per_m"],
            &fast_model_costs["output_per_m"]
        ),
        (
            &serde_json::json!(fast_row.standard.input),
            &serde_json::json!(fast_row.standard.output)
        ),
        "sessions/costs: the standard cells keep their per-million names"
    );
    assert_eq!(
        fast_model_costs["fast"],
        serde_json::json!({
            "input_per_m": fast.input,
            "cache_write_5m_per_m": fast.cache_write_5m,
            "cache_write_1h_per_m": fast.cache_write_1h,
            "cache_read_per_m": fast.cache_read,
            "output_per_m": fast.output,
        }),
        "sessions/costs: a model that serves fast mode answers its five fast cells"
    );
    assert_eq!(
        row(plain_model).get("fast"),
        Some(&serde_json::Value::Null),
        "sessions/costs: a model without them answers null"
    );
}

#[tokio::test]
async fn the_price_routes_answer_the_long_context_set_beside_the_standard_cells() {
    // Served from the test table so a row with the block is there whatever the shipped table lists, and read from
    // that table key for key.
    let revisions = phoebis_ledger::test_tables::api_prices();
    let parts = common::admin_parts_full_priced(revisions.clone()).await;
    let table = revisions.in_force(common::NOW);
    let cookie = login(&parts.app, "admin-secret").await;
    let settings = json(get(&parts.app, "/admin/settings", Some(&cookie)).await).await;
    let pricing = json(get(&parts.app, "/admin/pricing", Some(&cookie)).await).await;
    let costs = json(get(&parts.app, "/admin/sessions/costs", Some(&cookie)).await).await;
    let (long_model, long_row) = table
        .models
        .iter()
        .find(|(_, row)| row.long_context.is_some())
        .expect("a row priced by prompt length");
    let (plain_model, plain_row) = table
        .models
        .iter()
        .find(|(_, row)| row.long_context.is_none())
        .expect("a row priced one way");
    let long = long_row.long_context.as_ref().unwrap();
    assert_eq!(
        (costs.get("version"), &costs["effective"]),
        (None, &serde_json::json!(table.effective)),
        "sessions/costs names the date of the test table's revision in force and no version: {costs}"
    );
    for (route, models) in [
        ("settings", &settings["api_prices"]["content"]["models"]),
        ("pricing", &pricing["api_prices"]["content"]["models"]),
    ] {
        assert_eq!(
            models[long_model],
            serde_json::to_value(long_row).unwrap(),
            "{route}: a banded model answers its threshold and the five cells over it under the file's names"
        );
        assert_eq!(
            models[plain_model],
            serde_json::to_value(plain_row).unwrap(),
            "{route}: a model priced one way answers its row as the file holds it"
        );
        assert!(
            models[plain_model].get("long_context").is_none(),
            "{route}: as its file row carries no long_context member: {models}"
        );
    }
    let row = |model: &str| {
        costs["models"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["model"] == model)
            .cloned()
            .unwrap_or_else(|| panic!("sessions/costs lists {model}: {costs}"))
    };
    let long_model_costs = row(long_model);
    assert_eq!(
        long_model_costs["long_context"],
        serde_json::json!({
            "over": long.over,
            "input_per_m": long.cells.input,
            "cache_write_5m_per_m": long.cells.cache_write_5m,
            "cache_write_1h_per_m": long.cells.cache_write_1h,
            "cache_read_per_m": long.cells.cache_read,
            "output_per_m": long.cells.output,
        }),
        "sessions/costs: a model priced by prompt length answers its threshold and the five cells over it"
    );
    assert_eq!(
        row(plain_model).get("long_context"),
        Some(&serde_json::Value::Null),
        "sessions/costs: a model priced one way answers null"
    );
}

#[tokio::test]
async fn quota_history_pool_traffic_and_sessions_read_the_ledger() {
    let parts = common::admin_parts_full_test_tables(None).await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let bucket = phoebis_ledger::bucket_of(now - HOUR);
    parts
        .db
        .insert_samples(
            &[
                phoebis_ledger::QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "five_hour".into(),
                    utilization: Some(0.4),
                    reset_at: Some(now + HOUR),
                    source: phoebis_ledger::SampleSource::Head,
                    observed_at: bucket * 1_000,
                },
                phoebis_ledger::QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket: bucket + 300,
                    window: "five_hour".into(),
                    utilization: Some(0.5),
                    reset_at: Some(now + HOUR),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: (bucket + 300) * 1_000,
                },
                phoebis_ledger::QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket,
                    window: "seven_day_fable".into(),
                    utilization: Some(0.1),
                    reset_at: None,
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: bucket * 1_000,
                },
            ],
            Some(&phoebis_ledger::ExtraUsageSampleRecord {
                account_id: "business".into(),
                bucket,
                is_enabled: true,
                in_use: None,
                monthly_limit: Some(5_000),
                used_credits: Some(10),
                utilization: Some(0.002),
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
    let quota = json(
        get(
            &parts.app,
            "/admin/accounts/business/quota?range=24h",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let windows = quota["windows"].as_array().unwrap();
    assert_eq!(
        windows
            .iter()
            .map(|w| w["id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["five_hour", "seven_day_fable"]
    );
    assert_eq!(windows[0]["samples"].as_array().unwrap().len(), 2);
    assert_eq!(
        (
            windows[0]["samples"][0]["at"].as_i64(),
            windows[0]["samples"][0]["utilization"].as_f64(),
            windows[0]["samples"][0]["source"].as_str()
        ),
        (Some(bucket * 1_000), Some(0.4), Some("head"))
    );
    assert_eq!(quota["extra_usage"][0]["used_credits"].as_u64(), Some(10));
    assert_eq!(
        get(&parts.app, "/admin/accounts/nope/quota", Some(&cookie))
            .await
            .status(),
        404
    );
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&cookie)).await;
    // The oldest request is answered in overage, so the day holds billed dollars beside the plan rows' equivalent.
    const OVERAGE: i64 = 4;
    for i in 0..5 {
        let mut seeded = record(
            &format!("t{i}"),
            now - i * HOUR,
            "claude-sonnet-5-5",
            &format!("s{}", i % 2),
        );
        if i == OVERAGE {
            let Record::Request { attempts, .. } = &mut seeded else {
                unreachable!("record builds a request")
            };
            attempts[0].overage_in_use = Some(true);
        }
        parts.ledger.record(seeded);
    }
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("t4").await.unwrap()
    })
    .await;
    // On the test tables' second entries, each row's 1,000 input and 100 output tokens of Sonnet 5.5 at $6 and $30 a
    // million are $0.009, so the five rows make $0.045 and the overage row $0.009 billed. At Sonnet 5.5's weight 2 a
    // row is 2 * (1,000 + 100 * 10) = 4,000 units, 80 of the Pro tier's 50 on the week, so the four plan rows make 320.
    let (dollars, billed) = (0.045, 0.009);
    let figure = 320.0;
    let traffic = json(
        get(
            &parts.app,
            "/admin/pools/main/traffic?range=24h",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            traffic["pool_id"].as_str(),
            traffic["bucket_seconds"].as_i64(),
            traffic["buckets"].as_array().unwrap().len()
        ),
        (Some("main"), Some(3_600), 25),
        "a 24-hour range off the hour boundary touches 25 hour buckets"
    );
    let total: u64 = traffic["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["requests"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 5);
    assert!(
        traffic["buckets"].as_array().unwrap().last().unwrap()["tokens"]
            .as_u64()
            .unwrap()
            > 0
    );
    let buckets = traffic["buckets"].as_array().unwrap();
    let summed = |read: &dyn Fn(&serde_json::Value) -> f64| -> serde_json::Value {
        serde_json::json!(buckets.iter().map(read).sum::<f64>())
    };
    assert!(
        close_to(&summed(&|b| b["billed_usd"].as_f64().unwrap()), billed)
            && close_to(&summed(&|b| b["cost_usd"].as_f64().unwrap()), dollars)
            && close_to(&summed(&|b| b["equivalent"].as_f64().unwrap()), figure),
        "the buckets carry the overage row's dollars as billed and the plan rows' figure: {traffic}"
    );
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert!(
        close_to(&pool["cost_24h"], dollars)
            && close_to(&pool["billed_24h"], billed)
            && close_to(&pool["equivalent_24h"], figure),
        "the pool's day answers its billed dollars and its Pro-week figure beside its dollars: {pool}"
    );
    let board = json(get(&parts.app, "/admin/dashboard", Some(&cookie)).await).await;
    assert!(
        close_to(&board["cost_24h"], dollars)
            && close_to(&board["billed_24h"], billed)
            && close_to(&board["equivalent_24h"], figure),
        "the dashboard's day answers the same figures: {board}"
    );
    let hourly = board["hourly"].as_array().unwrap();
    let hourly_sum = |read: &dyn Fn(&serde_json::Value) -> f64| -> serde_json::Value {
        serde_json::json!(hourly.iter().map(read).sum::<f64>())
    };
    assert!(
        close_to(&hourly_sum(&|h| h["billed"].as_f64().unwrap()), billed)
            && close_to(&hourly_sum(&|h| h["equivalent"].as_f64().unwrap()), figure),
        "the hours sum to the day: {board}"
    );
    assert_eq!(
        get(&parts.app, "/admin/pools/nope/traffic", Some(&cookie))
            .await
            .status(),
        404
    );
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let rows = sessions["sessions"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "one row per (key, session) seen in the ledger, no pin needed"
    );
    assert_eq!(
        (
            rows[0]["session_id"].as_str(),
            rows[0]["spend"]["requests"].as_u64(),
            rows[0]["last_request_at"].as_i64(),
            rows[0]["pinned"].as_bool(),
            rows[0]["account_id"].as_str()
        ),
        (
            Some("s0"),
            Some(3),
            Some(now),
            Some(false),
            Some("business")
        )
    );
}

/// The harness on the ledger's test cost model, where `claude-mystery-2` sits in a tier that weighs no model and
/// `claude-opus-5` carries a null weight, so neither prices on any window, and `claude-sonnet-5-5` prices at its own
/// weight.
async fn on_test_costs() -> (common::Full, String) {
    let parts =
        common::admin_parts_full_costed(phoebis_ledger::test_tables::subscription_costs()).await;
    let cookie = login(&parts.app, "admin-secret").await;
    (parts, cookie)
}

/// The entry of `list` whose `field` reads `value`.
fn entry_of(list: &serde_json::Value, field: &str, value: serde_json::Value) -> serde_json::Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|e| e[field] == value)
        .cloned()
        .unwrap_or_else(|| panic!("an entry with {field} {value}: {list}"))
}

/// Two hours ago a priced plan request alone, an hour ago a priced one beside one the cost model cannot weigh, on
/// `business` through the `desktop` key of the `main` pool.
async fn an_hour_with_an_unweighted_plan_row() -> (common::Full, String) {
    let (parts, cookie) = on_test_costs().await;
    let now = common::NOW;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&cookie)).await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let generation = parts.store.api_key("desktop").unwrap().unwrap().created_at;
    for (id, ago, model) in [
        ("early", 2, "claude-sonnet-5-5"),
        ("priced", 1, "claude-sonnet-5-5"),
        ("unweighted", 1, "claude-mystery-2"),
    ] {
        parts
            .ledger
            .record(record_at(id, now - ago * HOUR, model, "s1", generation));
    }
    for id in ["early", "priced", "unweighted"] {
        common::landed(&parts, id).await;
    }
    (parts, cookie)
}

/// The hour `ago` hours before the rig's clock, as a point's or a bucket's `at`.
fn hour_ago(ago: i64) -> serde_json::Value {
    serde_json::json!(phoebis_ledger::hour_of(common::NOW - ago * HOUR) * 1_000)
}

#[tokio::test]
async fn a_plan_row_the_cost_model_cannot_weigh_nulls_the_figure_on_every_route_that_sums_it() {
    let (parts, cookie) = an_hour_with_an_unweighted_plan_row().await;
    let at = hour_ago;

    let board = json(get(&parts.app, "/admin/dashboard", Some(&cookie)).await).await;
    assert!(
        board["equivalent_24h"].is_null()
            && entry_of(&board["hourly"], "at", at(1))["equivalent"].is_null()
            && positive(&entry_of(&board["hourly"], "at", at(2))["equivalent"]),
        "the day and the hour holding the unweighted row read null, the hour before its figure: {board}"
    );

    let keys = json(get(&parts.app, "/admin/keys", Some(&cookie)).await).await;
    let key = entry_of(&keys["keys"], "id", serde_json::json!("desktop"));
    assert!(
        key["usage_7d"]["equivalent"].is_null() && key["lifetime"]["equivalent"].is_null(),
        "the key's week and lifetime read null: {key}"
    );

    let pools = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await;
    let pool = entry_of(&pools["pools"], "id", serde_json::json!("main"));
    assert!(
        pool["equivalent_24h"].is_null()
            && entry_of(&pool["traffic_24h"], "at", at(1))["equivalent"].is_null()
            && positive(&entry_of(&pool["traffic_24h"], "at", at(2))["equivalent"]),
        "the pool's day and its traffic buckets read the figure the same way: {pool}"
    );
    let traffic = json(
        get(
            &parts.app,
            "/admin/pools/main/traffic?range=24h",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert!(
        entry_of(&traffic["buckets"], "at", at(1))["equivalent"].is_null()
            && positive(&entry_of(&traffic["buckets"], "at", at(2))["equivalent"]),
        "{traffic}"
    );

    let breakdown = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=model",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let unweighted = row_of(&breakdown, "claude-mystery-2");
    assert!(
        unweighted["cost_equivalent"].is_null() && unweighted["cache_equivalent"].is_null(),
        "the unweighted model's group reads a null figure: {unweighted}"
    );
    let sonnet = row_of(&breakdown, "claude-sonnet-5-5");
    assert!(
        positive(&sonnet["cost_equivalent"]),
        "a group whose plan rows all priced reads its figure: {sonnet}"
    );

    let series = json(
        get(
            &parts.app,
            "/admin/analytics/series?range=24h&group_by=all",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let group_at = |ago: i64| entry_of(&series["points"], "at", at(ago))["groups"][0].clone();
    assert!(
        group_at(1)["cost_equivalent"].is_null() && positive(&group_at(2)["cost_equivalent"]),
        "a series bucket's group reads null where its own rows priced nothing: {series}"
    );
}

#[tokio::test]
async fn the_burn_flags_a_bucket_holding_a_plan_row_the_cost_model_cannot_weigh_and_never_an_idle_one(
) {
    let (parts, cookie) = an_hour_with_an_unweighted_plan_row().await;
    let at = hour_ago;
    let burn = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let point = |ago: i64| {
        burn["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["group"] == "business" && p["at"] == at(ago))
            .cloned()
            .unwrap_or_else(|| panic!("a business point {ago} hours ago: {burn}"))
    };
    let unpriced = point(1);
    assert!(
        null_field(&unpriced["equivalent_by_tier"], PRO) && unpriced["unpriced"] == true,
        "the bucket holding the unweighted row reads a null figure and says so: {unpriced}"
    );
    let priced = point(2);
    assert!(
        positive(&priced["equivalent_by_tier"][PRO]) && priced["unpriced"] == false,
        "a bucket whose rows priced reads no flag: {priced}"
    );
    let idle = point(5);
    assert!(
        null_field(&idle["equivalent_by_tier"], PRO) && idle["unpriced"] == false,
        "an idle bucket's null figure carries no flag: {idle}"
    );
}

#[tokio::test]
async fn the_breakdown_counts_the_plan_served_credits_and_probes_and_nulls_the_probe_figure_on_its_own(
) {
    let (parts, cookie) = on_test_costs().await;
    let at = common::NOW - HOUR;
    // Two credits a plan account served, one at each TTL, and one an API key account served.
    for (account, five_minutes, hour, kind) in [
        ("business", 1_000, 0, None),
        ("business", 0, 500, None),
        ("direct", 300, 0, Some(AccountKind::ApiKey)),
    ] {
        parts
            .ledger
            .record(Record::Keepalive(phoebis_ledger::KeepaliveDelta {
                at,
                key_id: "desktop".into(),
                pool_id: "main".into(),
                account_id: account.into(),
                canonical_model: "claude-sonnet-5-5".into(),
                kind: "inference".into(),
                kept_warm_requests: 1,
                kept_warm_5m_tokens: five_minutes,
                kept_warm_1h_tokens: hour,
                account_kind: kind,
                ..Default::default()
            }));
    }
    // On the plan, a request the cost model weighs and two probes it cannot weigh, one on a null weight and one on a
    // tier of no weighted model. Through the API key account, one probe.
    let probe = |id: &str, model: &str, account: &str, account_kind: AccountKind| {
        let mut row = record(id, at, model, "s1");
        if let Record::Request {
            request, attempts, ..
        } = &mut row
        {
            request.kind = "probe".into();
            attempts[0].account_id = account.into();
            attempts[0].account_kind = account_kind;
        }
        row
    };
    parts
        .ledger
        .record(record("plain", at, "claude-sonnet-5-5", "s1"));
    parts.ledger.record(probe(
        "probe-null-weight",
        "claude-opus-5",
        "business",
        AccountKind::Oauth,
    ));
    parts.ledger.record(probe(
        "probe-unweighted",
        "claude-mystery-2",
        "business",
        AccountKind::Oauth,
    ));
    parts.ledger.record(probe(
        "probe-billed",
        "claude-sonnet-5-5",
        "direct",
        AccountKind::ApiKey,
    ));
    for id in [
        "plain",
        "probe-null-weight",
        "probe-unweighted",
        "probe-billed",
    ] {
        common::landed(&parts, id).await;
    }
    let body = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let business = row_of(&body, "business");
    assert!(
        positive(&business["cost_equivalent"]) && business["probe_equivalent"].is_null(),
        "the plan probes null the probe figure, and the request row, priced at its own weight, keeps the group's: \
         {business}"
    );
    assert_eq!(
        (&business["kept_warm"], &business["probes"]),
        (
            &serde_json::json!({
                "requests": 2, "tokens_5m": 1_000, "tokens_1h": 500,
                "plan_requests": 2, "plan_tokens_5m": 1_000, "plan_tokens_1h": 500
            }),
            &serde_json::json!({"failed": 0, "held": 0, "ok": 2, "plan_ok": 2, "skipped": 0, "unsent_failed": 0})
        ),
        "every credit and answered probe of the plan account counts as plan-served: {business}"
    );
    let direct = row_of(&body, "direct");
    assert_eq!(
        (
            &direct["kept_warm"],
            &direct["probes"],
            &direct["probe_equivalent"]
        ),
        (
            &serde_json::json!({
                "requests": 1, "tokens_5m": 300, "tokens_1h": 0,
                "plan_requests": 0, "plan_tokens_5m": 0, "plan_tokens_1h": 0
            }),
            &serde_json::json!({"failed": 0, "held": 0, "ok": 1, "plan_ok": 0, "skipped": 0, "unsent_failed": 0}),
            &serde_json::json!({"cost": 0.0, "wasted": 0.0})
        ),
        "the API key account's credit and probe count as billed, and its probe figure reads the zero of no plan \
         row: {direct}"
    );
}

/// The request count on a session row is the ledger's over the session's life, its spend's, so a pin the ledger has no
/// row for answers no spend, which a reader counts as no request.
#[tokio::test]
async fn a_pin_the_ledger_has_no_row_for_reads_a_zero_request_count() {
    // The router loads the pins at spawn and purges any whose key names no pool, so the pool, the key, and
    // the pins are written through one harness and the store is handed to the one under test.
    let seed = common::admin_parts_full().await;
    let seeding = login(&seed.app, "admin-secret").await;
    post(&seed.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&seeding)).await;
    post(
        &seed.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&seeding),
    )
    .await;
    let now = common::NOW;
    for session in ["served", "silent"] {
        seed.store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: "desktop".into(),
                session_id: session.into(),
                agent_id: "main".into(),
                model: "claude-sonnet-5".into(),
                account_id: "business".into(),
                epoch: 1,
                created_at: now - 10,
                last_used_at: now - 5,
                key_generation: common::generation(&seed.store, "desktop"),
                incarnation: 1,
                burn: phoebis_store::PinBurn::default(),
                burn_at: None,
                burn_banded: phoebis_store::PinBurn::default(),
                burn_fast: phoebis_store::PinBurn::default(),
                burn_unmetered: phoebis_store::PinBurn::default(),
                burn_unmetered_model: None,
                last_input_tokens: 0,
                last_refresh_at: 0,
                cache_ttl_ms: 300_000,
                shed: None,
                static_hash: None,
                tail_hash: None,
                lane: phoebis_routing::lane_key("claude-sonnet-5", "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: None,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    let parts = common::admin_parts_full_on(seed.store.clone(), seed.clock_cell.clone()).await;
    let cookie = login(&parts.app, "admin-secret").await;
    let generation = common::generation(&seed.store, "desktop");
    for i in 0..3 {
        parts.ledger.record(record_at(
            &format!("p{i}"),
            now - i * HOUR,
            "claude-sonnet-5",
            "served",
            generation,
        ));
    }
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("p2").await.unwrap()
    })
    .await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = |session: &str| {
        sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["session_id"] == session)
            .unwrap_or_else(|| panic!("{session} is listed"))
            .clone()
    };
    assert_eq!(
        (
            row("served")["spend"]["requests"].as_u64(),
            row("served")["pinned"].as_bool()
        ),
        (Some(3), Some(true)),
        "a pin the ledger saw carries the ledger's count"
    );
    assert_eq!(
        row("silent")["spend"],
        serde_json::Value::Null,
        "a pin with no ledger row answers no spend"
    );
    assert_eq!(row("silent")["pinned"].as_bool(), Some(true));
}

/// The route reads each account's tier from the routing snapshot, the selector's own read, so the store's tier column
/// is not on the route's path and a failed read of it cannot fail the route.
#[tokio::test]
async fn the_sessions_route_prices_from_the_snapshots_tier_so_a_failed_store_tier_read_leaves_it_at_200(
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let clock_cell = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(common::NOW));
    let store = std::sync::Arc::new(
        phoebis_store::Store::open(
            &path,
            &phoebis_store::StorageKey::generate(),
            common::clock_of(&clock_cell),
        )
        .unwrap(),
    );
    // The router loads the pins at spawn, so the pool, the key and the pin are written through one harness and
    // the store is handed to the one under test.
    let seed = common::admin_parts_full_on(store.clone(), clock_cell.clone()).await;
    let seeding = login(&seed.app, "admin-secret").await;
    post(&seed.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&seeding)).await;
    post(
        &seed.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&seeding),
    )
    .await;
    let now = common::NOW;
    store
        .upsert_pin(&phoebis_store::PinRow {
            key_id: "desktop".into(),
            session_id: "planned".into(),
            agent_id: "main".into(),
            model: "claude-sonnet-5".into(),
            account_id: "business".into(),
            epoch: 1,
            created_at: now - 10,
            last_used_at: now - 5,
            key_generation: common::generation(&store, "desktop"),
            incarnation: 1,
            burn: phoebis_store::PinBurn::default(),
            burn_at: None,
            burn_banded: phoebis_store::PinBurn::default(),
            burn_fast: phoebis_store::PinBurn::default(),
            burn_unmetered: phoebis_store::PinBurn::default(),
            burn_unmetered_model: None,
            last_input_tokens: 0,
            last_refresh_at: 0,
            cache_ttl_ms: 300_000,
            shed: None,
            static_hash: None,
            tail_hash: None,
            lane: phoebis_routing::lane_key("claude-sonnet-5", "standard", "none", "-"),
            entrypoint: None,
            mark: None,
            auxiliary_only: false,
            effort: None,
            ended: false,
            thinking_sums: Default::default(),
            bind: None,
            compacted: false,
            parent_agent_id: None,
            marker: None,
            keepalive_stopped: false,
        })
        .unwrap();
    let parts = common::admin_parts_full_on(store, clock_cell).await;
    let cookie = login(&parts.app, "admin-secret").await;
    // The snapshot takes Ultra before the column goes, so the pin's zero burn reads a share of 0, where an account
    // with no tier reads null.
    set_max_20x(&parts).await;
    // Every store read of the tier names the column, so it fails from here on.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "ALTER TABLE accounts RENAME COLUMN subscription_tier TO subscription_tier_held;",
    )
    .unwrap();
    drop(conn);
    let listed = get(&parts.app, "/admin/sessions", Some(&cookie)).await;
    assert_eq!(listed.status(), 200);
    let sessions = json(listed).await;
    let row = sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == "planned")
        .unwrap_or_else(|| panic!("no row for planned: {sessions}"))
        .clone();
    assert_eq!(
        (&row["burn_unit"], &row["burn"]),
        (&serde_json::json!("window_share"), &serde_json::json!(0.0)),
        "the pin prices as a share of the snapshot's Ultra window: {row}"
    );
}

/// `record_at`'s request of `agent` and `kind` on `session` under the desktop key's `key_generation`.
fn agent_request(
    id: &str,
    at: i64,
    session: &str,
    agent: &str,
    kind: &str,
    key_generation: i64,
) -> Record {
    let Record::Request {
        request, attempts, ..
    } = record_at(id, at, "claude-sonnet-5", session, key_generation)
    else {
        unreachable!("record_at builds a request")
    };
    let origin = if kind == "probe" {
        "keepalive"
    } else {
        "client"
    };
    Record::Request {
        request: RequestRecord {
            agent_id: Some(agent.into()),
            kind: kind.into(),
            origin: origin.into(),
            ..request
        },
        attempts,
        bodies: None,
    }
}

/// `agent_request`'s inference request, refused by the router with no attempt. `finish` sets the flag and the
/// outcome on a refusal, and the harness's `record` skips the assembler, so the request spells both.
fn refused_request(id: &str, at: i64, session: &str, agent: &str, key_generation: i64) -> Record {
    let Record::Request { request, .. } =
        agent_request(id, at, session, agent, "inference", key_generation)
    else {
        unreachable!("agent_request builds a request")
    };
    Record::Request {
        request: RequestRecord {
            refused: true,
            outcome: "rejected".into(),
            status: None,
            attempts: 0,
            ..request
        },
        attempts: Vec::new(),
        bodies: None,
    }
}

/// The harness with the pool `main` over `business` and the key `desktop`, the key's generation and its secret.
async fn sessions_on_desktop() -> (common::Full, String, i64, String) {
    on_desktop(common::admin_parts_full().await).await
}

/// `sessions_on_desktop` over the harness `parts`.
async fn on_desktop(parts: common::Full) -> (common::Full, String, i64, String) {
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&cookie)).await;
    let secret = common::created_key_secret(
        &parts.app,
        &cookie,
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
    )
    .await;
    let generation = common::generation(&parts.store, "desktop");
    (parts, cookie, generation, secret)
}

fn sessions_row(sessions: &serde_json::Value, session: &str) -> serde_json::Value {
    sessions["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == session)
        .unwrap_or_else(|| panic!("no row for {session}: {sessions}"))
        .clone()
}

/// The companion keeps the session listed with no request inside the session expiry, so only a read over the
/// session's life finds its newest request.
#[tokio::test]
async fn a_companion_sessions_last_request_reads_its_newest_request_past_the_session_expiry() {
    let (parts, cookie, generation, secret) = sessions_on_desktop().await;
    common::report_as_the_mod(
        &parts.keepalive,
        &secret,
        serde_json::json!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s-companion",
            "instance_id": "i1",
            "sequence": 1
        }),
    )
    .await;
    let at = common::NOW - 25 * HOUR;
    parts.ledger.record(agent_request(
        "r-old",
        at,
        "s-companion",
        "main",
        "inference",
        generation,
    ));
    common::landed(&parts, "r-old").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-companion");
    assert_eq!(
        row["last_request_at"].as_i64(),
        Some(at),
        "the newest request 25 hours back, past the 24-hour expiry: {row}"
    );
}

/// Main was placed, the subagent was placed next, and main moved twice, so main's pin holds the router's fourth
/// number. A helper call of main then placed a pin of its own. Main's placement and the helper call's carry the detail
/// that the ledger writes for a placement, its flag false on main's and true on the helper call's. Each event stands at
/// or after the key's generation.
#[tokio::test]
async fn a_sessions_placements_count_mains_placements_and_moves_and_no_other_agents() {
    // The router loads the pins at spawn, so the pool, the key and the pins are written through one harness and
    // the store is handed to the one under test.
    let seed = common::admin_parts_full().await;
    let seeding = login(&seed.app, "admin-secret").await;
    post(&seed.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&seeding)).await;
    post(
        &seed.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&seeding),
    )
    .await;
    let generation = common::generation(&seed.store, "desktop");
    let now = common::NOW;
    for (agent, epoch) in [("main", 4), ("worker-1", 2)] {
        seed.store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: "desktop".into(),
                session_id: "s-placed".into(),
                agent_id: agent.into(),
                model: "claude-sonnet-5".into(),
                account_id: "business".into(),
                epoch,
                created_at: now - 10,
                last_used_at: now - 5,
                key_generation: generation,
                incarnation: 1,
                burn: phoebis_store::PinBurn::default(),
                burn_at: None,
                burn_banded: phoebis_store::PinBurn::default(),
                burn_fast: phoebis_store::PinBurn::default(),
                burn_unmetered: phoebis_store::PinBurn::default(),
                burn_unmetered_model: None,
                last_input_tokens: 0,
                last_refresh_at: 0,
                cache_ttl_ms: 300_000,
                shed: None,
                static_hash: None,
                tail_hash: None,
                lane: phoebis_routing::lane_key("claude-sonnet-5", "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: None,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    let parts = common::admin_parts_full_on(seed.store.clone(), seed.clock_cell.clone()).await;
    let cookie = login(&parts.app, "admin-secret").await;
    // The ledger's own detail of a placement, so the case reads the arm that writes the flag beside the count that
    // reads it.
    let placed = |epoch, auxiliary_only| {
        phoebis_ledger::event_of(&phoebis_routing::RouterEvent::PinCreated {
            pin: phoebis_store::PinKey::new("desktop", "s-placed", "main", "claude-sonnet-5"),
            account_id: "business".into(),
            epoch,
            pool_id: Some("main".into()),
            at: generation,
            auxiliary_only,
        })
        .expect("a pin row")
        .detail
    };
    for (at, kind, agent, detail) in [
        (generation, "pin_created", "main", placed(1, false)),
        (generation + 100, "pin_created", "worker-1", None),
        (generation + 200, "pin_migrated", "main", None),
        (generation + 300, "pin_migrated", "main", None),
        (generation + 400, "pin_created", "main", placed(5, true)),
    ] {
        parts.ledger.record(Record::Event(EventRecord {
            at,
            kind: kind.into(),
            account_id: Some("business".into()),
            key_id: Some("desktop".into()),
            session_id: Some("s-placed".into()),
            agent_id: Some(agent.into()),
            detail,
            ..Default::default()
        }));
    }
    // The writer lands its channel in order, so the events stand once the request does.
    parts.ledger.record(agent_request(
        "r-placed",
        now - 1_000,
        "s-placed",
        "main",
        "inference",
        generation,
    ));
    common::landed(&parts, "r-placed").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-placed");
    assert_eq!(
        row["placements"].as_u64(),
        Some(3),
        "main's placement and its two moves, the subagent's placement and the helper call's left out: {row}"
    );
}

#[tokio::test]
async fn a_sessions_last_inference_reads_its_turn_and_its_last_request_the_later_token_count_past_a_probe(
) {
    let (parts, cookie, generation, _) = sessions_on_desktop().await;
    let now = common::NOW;
    for (id, at, kind) in [
        ("r-turn", now - 3_000, "inference"),
        ("r-count", now - 2_000, "count_tokens"),
        ("r-probe", now - 1_000, "probe"),
    ] {
        parts
            .ledger
            .record(agent_request(id, at, "s-kinds", "main", kind, generation));
    }
    common::landed(&parts, "r-probe").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-kinds");
    assert_eq!(
        (
            row["last_inference_at"].as_i64(),
            row["last_request_at"].as_i64()
        ),
        (Some(now - 3_000), Some(now - 2_000)),
        "the turn is the newest inference, the token count the newest request, the probe neither: {row}"
    );
}

/// The session holds no pin. Main's refused request two days back is the session's first, the subagent's refused
/// request a day later is its own first, ahead of its served one, and main's served request inside the hour keeps
/// the session listed. A second subagent's one request was refused, so it makes no entry.
#[tokio::test]
async fn a_session_and_each_agent_read_their_first_request_refused_ones_kept_past_the_expiry() {
    let (parts, cookie, generation, _) = sessions_on_desktop().await;
    let now = common::NOW;
    let day = 24 * HOUR;
    for request in [
        refused_request(
            "r-main-refused",
            now - 2 * day,
            "s-first",
            "main",
            generation,
        ),
        refused_request(
            "r-worker-refused",
            now - day,
            "s-first",
            "worker-1",
            generation,
        ),
        agent_request(
            "r-worker-served",
            now - day + HOUR,
            "s-first",
            "worker-1",
            "inference",
            generation,
        ),
        refused_request(
            "r-refused-only",
            now - day + 2 * HOUR,
            "s-first",
            "worker-2",
            generation,
        ),
        agent_request(
            "r-main-served",
            now - 1_000,
            "s-first",
            "main",
            "inference",
            generation,
        ),
    ] {
        parts.ledger.record(request);
    }
    common::landed(&parts, "r-main-served").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-first");
    assert_eq!(
        (row["pinned"].as_bool(), row["first_request_at"].as_i64()),
        (Some(false), Some(now - 2 * day)),
        "the session's first request is main's refused one, two days back: {row}"
    );
    let entries: Vec<&str> = row["agent_requests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["agent_id"].as_str())
        .collect();
    assert_eq!(
        entries,
        ["main", "worker-1"],
        "worker-2, whose requests were all refused, makes no entry: {row}"
    );
    let worker = row["agent_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["agent_id"] == "worker-1")
        .unwrap_or_else(|| panic!("no entry for worker-1: {row}"))
        .clone();
    assert_eq!(
        (
            worker["first_request_at"].as_i64(),
            worker["spend"]["requests"].as_u64()
        ),
        (Some(now - day), Some(1)),
        "the subagent's first request is its own refused one, and its count holds the served one alone: {worker}"
    );
    assert_eq!(
        row["day"]["requests"],
        serde_json::json!({ "other": 2 }),
        "the day holds the two served requests, the subagent's refused one in its first hour left out: {row}"
    );
}

/// `now` stands 16 minutes and 40 seconds into its hour, so each request lies in the hour its offset names. The
/// request inside the current hour keeps the session listed.
#[tokio::test]
async fn a_sessions_day_counts_the_hour_24_hours_back_and_leaves_out_the_hour_before_it() {
    let (parts, cookie, generation, _) = sessions_on_desktop().await;
    let now = common::NOW;
    for (id, at) in [
        ("r-day-before", now - 25 * HOUR),
        ("r-day-first", now - 24 * HOUR),
        ("r-day-now", now - 1_000),
    ] {
        parts.ledger.record(agent_request(
            id,
            at,
            "s-day",
            "main",
            "inference",
            generation,
        ));
    }
    common::landed(&parts, "r-day-now").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-day");
    assert_eq!(
        row["day"]["requests"],
        serde_json::json!({ "other": 2 }),
        "the day holds the request of the hour 24 hours back and the current hour's, the one before them left out: {row}"
    );
}

/// The first poll fills the session, so the two later requests reach the fold through the read of the rows landed
/// since, in landing order: `r-tie-b` lands first and `r-tie-a` last.
#[tokio::test]
async fn two_requests_of_one_instant_landing_after_a_poll_answer_the_greater_ids_user_agent() {
    let (parts, cookie, generation, _) = sessions_on_desktop().await;
    let now = common::NOW;
    let sent = |id: &str, at: i64, user_agent: &str| {
        let Record::Request {
            request, attempts, ..
        } = agent_request(id, at, "s-tie", "main", "inference", generation)
        else {
            unreachable!("agent_request builds a request")
        };
        Record::Request {
            request: RequestRecord {
                user_agent: Some(user_agent.into()),
                ..request
            },
            attempts,
            bodies: None,
        }
    };
    parts.ledger.record(sent(
        "r-tie-0",
        now - 5_000,
        "claude-cli/2.1.300 (external, cli)",
    ));
    common::landed(&parts, "r-tie-0").await;
    let first = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    assert_eq!(
        sessions_row(&first, "s-tie")["spend"]["requests"].as_u64(),
        Some(1)
    );
    for (id, user_agent) in [
        ("r-tie-b", "claude-cli/2.1.302 (external, cli)"),
        ("r-tie-a", "claude-cli/2.1.301 (external, cli)"),
    ] {
        parts.ledger.record(sent(id, now - 1_000, user_agent));
        common::landed(&parts, id).await;
    }
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-tie");
    assert_eq!(
        (
            row["spend"]["requests"].as_u64(),
            row["user_agent"].as_str()
        ),
        (Some(3), Some("claude-cli/2.1.302 (external, cli)")),
        "the greater id of the one instant names the user agent, whichever landed last: {row}"
    );
}

/// `a-billed` serves an overage request and `b-plan` a plan-funded one received last, so `b-plan` is the newest account
/// of the session and of main. `c-unpriced` serves an overage request that lands last on a model the case's price list
/// lacks, so it bills $0. On the list, a Sonnet 5 request's 1,000 input and 100 output tokens at $1,000 and $5,000 a
/// million cost $1.50.
#[tokio::test]
async fn a_sessions_billed_dollars_stand_under_the_account_that_served_them_with_no_plan_or_zero_entry(
) {
    let prices = phoebis_ledger::PriceRevisions::from_yaml(
        "revisions:\n  - effective: 2026-01-01\n    models:\n      claude-sonnet-5: {input: 1000, \
         cache_write_5m: 1000, cache_write_1h: 1000, cache_read: 1000, output: 5000}\n",
        "file",
    )
    .unwrap();
    let parts = common::admin_parts_full_priced(prices).await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#, Some(&cookie)).await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let generation = common::generation(&parts.store, "desktop");
    let now = common::NOW;
    let served = |id: &str, at: i64, account: &str, overage: bool, model: &str| {
        let Record::Request {
            request,
            mut attempts,
            ..
        } = agent_request(id, at, "s-billed", "main", "inference", generation)
        else {
            unreachable!("agent_request builds a request")
        };
        attempts[0].account_id = account.into();
        attempts[0].overage_in_use = overage.then_some(true);
        Record::Request {
            request: RequestRecord {
                model: model.into(),
                canonical_model: model.into(),
                ..request
            },
            attempts,
            bodies: None,
        }
    };
    for request in [
        served("r-billed", now - 3_000, "a-billed", true, "claude-sonnet-5"),
        served("r-plan", now - 1_000, "b-plan", false, "claude-sonnet-5"),
        served(
            "r-unpriced",
            now - 2_000,
            "c-unpriced",
            true,
            "claude-haiku-4-5",
        ),
    ] {
        parts.ledger.record(request);
    }
    common::landed(&parts, "r-unpriced").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-billed");
    assert_eq!(
        row["spend"]["billed_usd_by_account"],
        serde_json::json!({ "a-billed": 1.5 }),
        "the overage request's dollars under the account that served it, the plan request's and the $0 one's \
         under none: {row}"
    );
}

/// 11:00 UTC on `common::NOW`'s day, the start of the hour before the one that holds it.
const ELEVEN: i64 = common::NOW - 4_600_000;
const MINUTE: i64 = 60_000;

/// A price entry takes force at 11:30, inside the hour of `main`'s two client requests at 11:10 and 11:45 and of the
/// probe `w` sent at 11:20, so the session's client row and its probe row both stand in that hour. A request's 1,000
/// input tokens cost $1 under the first entry and $2 under the second, and the output costs nothing. The client
/// requests read $1 and $2, and the probe $1 apart from them, on the entry of an agent that sent no client request.
#[tokio::test]
async fn a_sessions_spend_prices_each_request_of_an_hour_a_price_entry_splits_with_its_probe_apart()
{
    let prices = phoebis_ledger::PriceRevisions::from_yaml(
        "revisions:\n  - effective: 2026-01-01\n    models:\n      claude-sonnet-5: {input: 1000, \
         cache_write_5m: 0, cache_write_1h: 0, cache_read: 0, output: 0}\n  - effective: 2026-10-11T11:30:00Z\n    \
         models:\n      claude-sonnet-5: {input: 2000, cache_write_5m: 0, cache_write_1h: 0, cache_read: 0, \
         output: 0}\n",
        "file",
    )
    .unwrap();
    let (parts, cookie, generation, _) =
        on_desktop(common::admin_parts_full_priced(prices).await).await;
    for request in [
        agent_request(
            "r-early",
            ELEVEN + 10 * MINUTE,
            "s-split",
            "main",
            "inference",
            generation,
        ),
        agent_request(
            "r-probe",
            ELEVEN + 20 * MINUTE,
            "s-split",
            "w",
            "probe",
            generation,
        ),
        agent_request(
            "r-late",
            ELEVEN + 45 * MINUTE,
            "s-split",
            "main",
            "inference",
            generation,
        ),
    ] {
        parts.ledger.record(request);
    }
    common::landed(&parts, "r-late").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-split");
    assert_eq!(
        (&row["spend"]["usd"], &row["spend"]["probes"]["usd"]),
        (&serde_json::json!(3.0), &serde_json::json!(1.0)),
        "each request at the entry in force at its receipt, the probe apart: {row}"
    );
    let w = row["agent_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["agent_id"] == "w")
        .unwrap_or_else(|| panic!("no entry for w: {row}"))
        .clone();
    assert_eq!(
        (
            w["spend"]["requests"].as_u64(),
            w["spend"]["probes"]["requests"].as_u64(),
            w["model"].as_str()
        ),
        (Some(0), Some(1), Some("claude-sonnet-5")),
        "the probe names its agent's entry and adds to its probes alone: {w}"
    );
}

/// The band opens at 12:00 UTC, and a plan request received at 11:59:00 completes at 12:00:30 inside it, on the Max
/// 20x tier, whose 5-hour window holds 20,000 units at a factor of 0.5 inside the band. Its 1,000 input and 100 output
/// tokens weigh 1,000 + 100 x 10 = 2,000 units, so its 5-hour share reads 2,000 / 20,000 / 0.5 = 0.2.
#[tokio::test]
async fn a_plan_request_that_completes_inside_the_peak_band_reads_the_five_hour_share_of_its_completion(
) {
    let costs = phoebis_ledger::CostRevisions::from_yaml(
        "unit: {tier: default_claude_max_20x, window: seven_day}\nrevisions:\n  - effective: 2026-01-01\n    \
         capacity:\n      default_claude_max_20x: {five_hour: 20000, seven_day: 200000}\n    peak:\n      \
         zone: UTC\n      weekdays: false\n      \
         from_hour: 12\n      to_hour: 13\n      capacity_factor: {five_hour: 0.5, seven_day: 1}\n    \
         type_multiplier: {cache_read: 0.1, cache_write_1h: 2, cache_write_5m: 2, input: 1, output: 10}\n    \
         model_weight:\n      claude-sonnet-5: 1\n    model_windows: {}\n    overrides: {}\n    \
         tier_order: [fable, opus, sonnet, haiku]\n    model_tier:\n      claude-sonnet-5: sonnet\n",
    )
    .unwrap();
    let (parts, cookie, generation, _) = on_desktop(
        common::admin_parts_full_costed(phoebis_ledger::test_tables::tables(costs)).await,
    )
    .await;
    // The writer stamps each attempt with the tier the router prices its account by.
    set_max_20x(&parts).await;
    let Record::Request {
        request, attempts, ..
    } = agent_request(
        "r-band",
        common::NOW - 1_060_000,
        "s-band",
        "main",
        "inference",
        generation,
    )
    else {
        unreachable!("agent_request builds a request")
    };
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            finished_at: Some(common::NOW - 970_000),
            ..request
        },
        attempts,
        bodies: None,
    });
    common::landed(&parts, "r-band").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-band");
    assert!(
        close_to(&row["spend"]["shares"]["business"]["five_hour"], 0.2),
        "the band at the request's completion halves the window: {row}"
    );
}

/// Two requests of 1,000 input and 100 output tokens on the API-key account `a-key`, each under the long-context
/// threshold of 1,500 while their prompts sum past it, price at the standard cells: 1,100 tokens at $1,000 a million
/// is $1.10 a request, billed under `api_key`. The long cells would read $5.50 a request.
#[tokio::test]
async fn two_requests_under_the_long_context_threshold_bill_at_the_standard_cells_under_api_key() {
    let prices = phoebis_ledger::PriceRevisions::from_yaml(
        "revisions:\n  - effective: 2026-01-01\n    models:\n      claude-sonnet-5:\n        input: 1000\n        \
         cache_write_5m: 1000\n        cache_write_1h: 1000\n        cache_read: 1000\n        output: 1000\n        \
         long_context: {over: 1500, input: 5000, cache_write_5m: 5000, cache_write_1h: 5000, cache_read: 5000, \
         output: 5000}\n",
        "file",
    )
    .unwrap();
    let (parts, cookie, generation, _) =
        on_desktop(common::admin_parts_full_priced(prices).await).await;
    for (id, at) in [
        ("r-key-1", common::NOW - 2_000),
        ("r-key-2", common::NOW - 1_000),
    ] {
        let Record::Request {
            request,
            mut attempts,
            ..
        } = agent_request(id, at, "s-key", "main", "inference", generation)
        else {
            unreachable!("agent_request builds a request")
        };
        attempts[0].account_id = "a-key".into();
        attempts[0].account_kind = AccountKind::ApiKey;
        parts.ledger.record(Record::Request {
            request,
            attempts,
            bodies: None,
        });
    }
    common::landed(&parts, "r-key-2").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-key");
    assert_eq!(
        (&row["spend"]["usd"], &row["spend"]["billed_usd"]),
        (
            &serde_json::json!(2.2),
            &serde_json::json!({ "api_key": 2.2 })
        ),
        "each prompt bands alone, and the dollars bill under the account's kind: {row}"
    );
}

/// `w` asks on Sonnet 5 on `business`, then two requests of one instant follow: `r-w-b` on Haiku 4.5 on `b`, which
/// lands first, and `r-w-a` on Sonnet 5 on `business`, which lands last. The greater id names `w`'s entry.
#[tokio::test]
async fn an_agents_entry_is_named_by_the_greater_id_of_its_newest_instant_whichever_lands_last() {
    let (parts, cookie, generation, _) = sessions_on_desktop().await;
    let now = common::NOW;
    for (id, at, model, account) in [
        ("r-w-1", now - 3_000, "claude-sonnet-5", "business"),
        ("r-w-b", now - 1_000, "claude-haiku-4-5", "b"),
        ("r-w-a", now - 1_000, "claude-sonnet-5", "business"),
    ] {
        let Record::Request {
            request,
            mut attempts,
            ..
        } = agent_request(id, at, "s-agent", "w", "inference", generation)
        else {
            unreachable!("agent_request builds a request")
        };
        attempts[0].account_id = account.into();
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                model: model.into(),
                canonical_model: model.into(),
                ..request
            },
            attempts,
            bodies: None,
        });
        common::landed(&parts, id).await;
    }
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row = sessions_row(&sessions, "s-agent");
    let w = row["agent_requests"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["agent_id"] == "w")
        .unwrap_or_else(|| panic!("no entry for w: {row}"))
        .clone();
    assert_eq!(
        (
            w["model"].as_str(),
            w["account_id"].as_str(),
            w["last_request_at"].as_i64(),
            w["spend"]["requests"].as_u64()
        ),
        (
            Some("claude-haiku-4-5"),
            Some("b"),
            Some(now - 1_000),
            Some(3)
        ),
        "the newest instant's greater id names the entry: {w}"
    );
}

#[tokio::test]
async fn a_non_numeric_limit_on_the_request_log_is_refused() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let refused = get(&parts.app, "/admin/requests?limit=abc", Some(&cookie)).await;
    assert_eq!(refused.status(), 400);
    let error = json(refused).await["error"].clone();
    assert!(
        error
            .as_str()
            .is_some_and(|text| text.starts_with("limit: ")),
        "the route's error body names the value: {error}"
    );
    assert_eq!(
        get(&parts.app, "/admin/requests?limit=5", Some(&cookie))
            .await
            .status(),
        200
    );
}

/// Whether the point answers `field` as null: a key the route left out indexes to null too, which a shape without
/// the field would pass.
fn null_field(point: &serde_json::Value, field: &str) -> bool {
    point.get(field) == Some(&serde_json::Value::Null)
}

/// Stores the Ultra tier on `business`, as a profile read does, and reloads the router, whose registry snapshot the
/// landing records each attempt's tier from: a row landed before the reload keeps the tier it recorded.
async fn set_max_20x(parts: &common::Full) {
    parts
        .store
        .set_profile(
            "business",
            r#"{"account":{"uuid":"u","email":"business@example.invalid"},"organization":{}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_max_20x".into()),
                since: Some(1_000_000),
                trial_ends_at: None,
            },
        )
        .unwrap();
    parts.router.reload().await.unwrap();
}

#[tokio::test]
async fn the_burn_route_answers_each_subscription_points_share_of_both_windows() {
    let (parts, cookie) = on_test_costs().await;
    let now = common::NOW;
    // An hour of a million input tokens on `business`.
    let million = |id: &str, at: i64, model: &str| {
        let mut row = record(id, at, model, "s1");
        if let Record::Request { attempts, .. } = &mut row {
            attempts[0].input_tokens = Some(1_000_000);
            attempts[0].output_tokens = None;
        }
        row
    };
    let opus = |id: &str, at: i64| million(id, at, "claude-opus-5-5");
    let business = |v: &serde_json::Value, at: i64| {
        v["points"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["group"] == "business" && p["at"] == phoebis_ledger::hour_of(at) * 1_000)
            .cloned()
            .unwrap_or_else(|| panic!("a bucket carries the recorded attempt: {v}"))
    };
    let burn_url = "/admin/analytics/burn?range=24h&group_by=account";
    // No tier on file yet: the upstream is a subscription whose window no table sizes, and its row records none.
    parts.ledger.record(opus("burn-0", now - 2 * HOUR));
    common::landed(&parts, "burn-0").await;
    let tierless = business(
        &json(get(&parts.app, burn_url, Some(&cookie)).await).await,
        now - 2 * HOUR,
    );
    assert!(
        tierless["unit"] == "window_share"
            && null_field(&tierless, "five_hour_share")
            && null_field(&tierless, "seven_day_share"),
        "a subscription with no tier prices no share: {tierless}"
    );
    set_max_20x(&parts).await;
    parts.ledger.record(opus("burn-1", now - HOUR));
    // Fable is the one model the test cost model gives a week of its own.
    parts
        .ledger
        .record(million("burn-fable", now - 3 * HOUR, "claude-fable-5-1"));
    for id in ["burn-1", "burn-fable"] {
        common::landed(&parts, id).await;
    }
    let burn = json(get(&parts.app, burn_url, Some(&cookie)).await).await;
    let earlier = business(&burn, now - 2 * HOUR);
    assert!(
        null_field(&earlier, "five_hour_share") && null_field(&earlier, "seven_day_share"),
        "the row landed before the tier keeps pricing no share: {earlier}"
    );
    assert_eq!(burn["group_by"], "account");
    let counts_every_token = |v: &serde_json::Value| {
        v["points"].as_array().unwrap().iter().all(|p| {
            let sides = p["cached_tokens"].as_u64().unwrap_or(0)
                + p["uncached_tokens"].as_u64().unwrap_or(0);
            p["tokens"].as_u64().is_some_and(|tokens| tokens >= sides)
        })
    };
    assert!(
        counts_every_token(&burn),
        "each point counts every token type, its cached and uncached input among them: {burn}"
    );
    let point = business(&burn, now - HOUR);
    let hour = point["at"].as_i64().unwrap();
    // On the test cost model a million Opus 5.5 input tokens at its weight 4 are 4,000,000 units, over Ultra's 100 on
    // the 5-hour window and 1,000 on the week, outside the weekday peak band on the rig's Sunday.
    let (five_hour, seven_day) = (40_000.0, 4_000.0);
    assert!(
        (point["five_hour_share"].as_f64().unwrap() - five_hour).abs() < 1e-9,
        "a million Opus 5.5 input tokens read the model's 5-hour share on Ultra: {point} against {five_hour}"
    );
    assert!(
        (point["seven_day_share"].as_f64().unwrap() - seven_day).abs() < 1e-9,
        "and its 7-day share: {point} against {seven_day}"
    );
    assert_eq!(
        (&point["unit"], &point["usd"]),
        (&serde_json::json!("window_share"), &serde_json::json!(0.0)),
        "a subscription spends no dollars: {point}"
    );
    // The same 4,000,000 units over the Pro tier's 50 on the week.
    let opus_figure = 80_000.0;
    assert!(
        close_to(&point["equivalent_by_tier"][PRO], opus_figure) && point["unpriced"] == false,
        "beside its shares the bucket reads the Pro-week figure, its model weighted: {point}"
    );
    assert!(
        null_field(&point, "model_week_share"),
        "Opus 5.5 has no week of its own: {point}"
    );
    let fable = business(&burn, now - 3 * HOUR);
    let fable_hour = fable["at"].as_i64().unwrap();
    // A million Fable input tokens at its weight 20 are 20,000,000 units, over half the week's 1,000 on the Fable week
    // and over the Pro tier's 50 on the week for the figure.
    let (week_share, fable_figure) = (40_000.0, 400_000.0);
    assert!(
        close_to(&fable["model_week_share"], week_share)
            && close_to(&fable["equivalent_by_tier"][PRO], fable_figure),
        "a Fable row reads its model week's share beside the shared windows and its figure: {fable}"
    );
    // The Opus row's 4,000,000 units over the Pro tier's 5 on the 5-hour window, off the band on the rig's Sunday. Opus
    // 5.5 draws no Fable week, so its bucket's Fable week figure reads a zero, while the Fable bucket's reads its units
    // over half of the Pro tier's 50, the Pro tier's Fable week.
    assert!(
        close_to(&point["five_hour_equivalent_by_tier"][PRO], 800_000.0)
            && close_to(&point["fable_equivalent_by_tier"][PRO], 0.0)
            && close_to(&fable["fable_equivalent_by_tier"][PRO], 800_000.0),
        "the Opus bucket's 5-hour figure and Fable week figure, then the Fable bucket's: {point} {fable}"
    );
    // The rig prices dollars on the shipped list, so the plan row's list dollars take no literal here: they read a
    // number of their own, apart from the bucket's billed dollars and its two figures.
    let plan_usd = point["plan_usd"].as_f64().unwrap_or(0.0);
    assert!(
        plan_usd > 0.0
            && point["equivalent_by_tier"][PRO] != plan_usd
            && point["five_hour_equivalent_by_tier"][PRO] != plan_usd,
        "plan_usd reads the plan row's own list dollars: {point}"
    );
    let mut keys: Vec<&str> = point
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "at",
            "cached_tokens",
            "equivalent_by_tier",
            "fable_equivalent_by_tier",
            "five_hour_equivalent_by_tier",
            "five_hour_share",
            "group",
            "model_week_share",
            "plan_usd",
            "seven_day_share",
            "tokens",
            "uncached_tokens",
            "unit",
            "unpriced",
            "usd"
        ],
        "a point carries its shares, its dollars on both sides, its three plan figures per tier and the unpriced flag: \
         {point}"
    );
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "burn-2".into(),
            received_at: now - HOUR,
            finished_at: Some(now - HOUR + 500),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            session_id: Some("s2".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "burn-2".into(),
            attempt: 1,
            account_id: "direct".into(),
            account_kind: AccountKind::ApiKey,
            started_at: now - HOUR,
            outcome: "succeeded".into(),
            input_tokens: Some(1_000),
            output_tokens: Some(100),
            ..Default::default()
        }],
        bodies: None,
    });
    let with_direct = wait_json(&parts.app, burn_url, &cookie, |v| {
        v["points"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["group"] == "direct" && p["usd"].as_f64().unwrap_or(0.0) > 0.0)
    })
    .await;
    assert!(
        with_direct["points"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["group"] == "direct")
            .all(|p| null_field(p, "five_hour_share")
                && null_field(p, "seven_day_share")
                && p["unit"] == "usd"),
        "an api_key account has no window to read a share of"
    );
    let by_key = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=key",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert!(
        counts_every_token(&by_key),
        "under every grouping: {by_key}"
    );
    let keyed = by_key["points"].as_array().unwrap();
    assert!(
        keyed
            .iter()
            .any(|p| p["uncached_tokens"].as_u64().unwrap_or(0) >= 1_000_000),
        "the key's bucket carries the subscription's tokens: {by_key}"
    );
    assert!(
        keyed.iter().all(|p| null_field(p, "five_hour_share")
            && null_field(p, "seven_day_share")
            && null_field(p, "model_week_share")
            && null_field(p, "unit")),
        "a key spans accounts whose window shares do not add, so with no filter naming one account it answers no \
         share and no unit"
    );
    let bucket_at = |points: &[serde_json::Value], at: i64| {
        points
            .iter()
            .find(|p| p["at"] == at)
            .cloned()
            .unwrap_or_else(|| panic!("a bucket at {at}: {points:?}"))
    };
    let keyed_opus = bucket_at(keyed, hour);
    assert!(
        close_to(&keyed_opus["equivalent_by_tier"][PRO], opus_figure),
        "the figure adds across accounts, the api_key row adding a zero to the subscription's: {keyed_opus}"
    );
    assert!(
        close_to(
            &bucket_at(keyed, fable_hour)["equivalent_by_tier"][PRO],
            fable_figure
        ),
        "and so does the Fable row's: {by_key}"
    );
    let one_account = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=key&accounts=business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let named = one_account["points"].as_array().unwrap();
    let named_opus = bucket_at(named, hour);
    assert!(
        named_opus["unit"] == "window_share"
            && close_to(&named_opus["five_hour_share"], five_hour)
            && close_to(&named_opus["seven_day_share"], seven_day)
            && named_opus["usd"] == 0.0,
        "a filter naming one account answers its unit and its shares under any grouping, its rows alone: {named_opus}"
    );
    assert!(
        close_to(
            &bucket_at(named, fable_hour)["model_week_share"],
            week_share
        ),
        "the model week's share among them: {one_account}"
    );
    let twice = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=key&accounts=business,business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let twice_opus = bucket_at(twice["points"].as_array().unwrap(), hour);
    assert!(
        twice_opus["unit"] == "window_share"
            && close_to(&twice_opus["five_hour_share"], five_hour)
            && close_to(&twice_opus["seven_day_share"], seven_day),
        "a name given twice counts once, so the filter still names one account: {twice_opus}"
    );
    let by_all = get(
        &parts.app,
        "/admin/analytics/burn?range=24h&group_by=all",
        Some(&cookie),
    )
    .await;
    assert_eq!(by_all.status(), 400, "the burn groups by no `all`");
    let by_pool = get(
        &parts.app,
        "/admin/analytics/burn?range=24h&group_by=pool",
        Some(&cookie),
    )
    .await;
    assert_eq!(
        by_pool.status(),
        200,
        "the burn groups by every dimension of the page's group-by"
    );
    let by_pool = json(by_pool).await;
    let pools: std::collections::BTreeSet<&str> = by_pool["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|p| p["group"].as_str())
        .collect();
    assert_eq!(
        pools,
        std::collections::BTreeSet::from(["main"]),
        "the groups are the pools the range's rows name: {by_pool}"
    );
}

#[tokio::test]
async fn the_reconciliations_route_lists_the_trailing_thirty_days_under_the_account_filter() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    // Three windows inside the trailing 30 days on two accounts, and one of `business` that ended a millisecond
    // before them.
    let planted = [
        ("business", "five_hour", now - DAY, 2.0),
        ("business", "seven_day", now - 3 * DAY, 1.1),
        ("other", "five_hour", now - 2 * DAY, 0.9),
        ("business", "five_hour", now - 30 * DAY - 1, 1.0),
    ];
    parts
        .db
        .write(|c| {
            for (account, window, window_end, ratio) in planted {
                c.execute(
                    "INSERT INTO window_reconciliations (account_id, window, window_end, first_reading_at, \
                     last_reading_at, observed_rise, predicted_share, ratio, requests, computed_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, 0.2, ?6, ?7, 3, ?8)",
                    rusqlite::params![
                        account,
                        window,
                        window_end,
                        window_end - 4 * HOUR,
                        window_end - HOUR,
                        0.2 / ratio,
                        ratio,
                        window_end + HOUR
                    ],
                )?;
            }
            Ok(())
        })
        .unwrap();
    let ends = |body: &serde_json::Value| {
        body["reconciliations"]
            .as_array()
            .unwrap_or_else(|| panic!("a list of rows: {body}"))
            .iter()
            .map(|r| {
                (
                    r["account_id"].as_str().unwrap().to_string(),
                    r["window"].as_str().unwrap().to_string(),
                    r["window_end"].as_i64().unwrap(),
                )
            })
            .collect::<Vec<_>>()
    };
    let every = json(
        get(
            &parts.app,
            "/admin/analytics/reconciliations",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        every.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["reconciliations", "request_retention_days"],
        "{every}"
    );
    assert_eq!(
        every["request_retention_days"].as_u64(),
        Some(
            phoebis_ledger::LedgerConfig::default()
                .retention_days
                .into()
        ),
        "the requests the ledger keeps, which bound how far back a window can be reconciled"
    );
    assert_eq!(
        ends(&every),
        [
            ("business".to_string(), "five_hour".to_string(), now - DAY),
            ("other".to_string(), "five_hour".to_string(), now - 2 * DAY),
            (
                "business".to_string(),
                "seven_day".to_string(),
                now - 3 * DAY
            ),
        ],
        "newest first, the window that ended before the trailing 30 days left out"
    );
    assert_eq!(
        every["reconciliations"][0],
        serde_json::json!({
            "account_id": "business",
            "window": "five_hour",
            "window_end": now - DAY,
            "first_reading_at": now - DAY - 4 * HOUR,
            "last_reading_at": now - DAY - HOUR,
            "observed_rise": 0.2,
            "predicted_share": 0.1,
            "ratio": 2.0,
            "requests": 3,
            "computed_at": now - DAY + HOUR,
        }),
        "a row carries its readings, its figures and its counts"
    );
    let business = json(
        get(
            &parts.app,
            "/admin/analytics/reconciliations?accounts=business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        ends(&business),
        [
            ("business".to_string(), "five_hour".to_string(), now - DAY),
            (
                "business".to_string(),
                "seven_day".to_string(),
                now - 3 * DAY
            ),
        ],
        "the filter keeps the named accounts' rows"
    );
}

#[tokio::test]
async fn the_refusal_count_route_answers_the_range_and_its_categories_under_the_account_filter() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    let (harmful, topic) = (Some("harmful_request"), Some("restricted_topic"));
    for (id, at, account, stop_reason, category) in [
        ("h1", now - 5 * HOUR, "business", "refusal", harmful),
        ("h2", now - 4 * HOUR, "business", "refusal", harmful),
        ("t1", now - 3 * HOUR, "business", "refusal", topic),
        ("n1", now - 2 * HOUR, "business", "refusal", None),
        ("t2", now - HOUR, "other", "refusal", topic),
        // Left out: an answer of another stop reason, and a refusal older than the default range.
        ("e1", now - HOUR, "business", "end_turn", None),
        ("old", now - DAY - HOUR, "business", "refusal", harmful),
    ] {
        let Record::Request {
            request,
            mut attempts,
            bodies,
        } = record(id, at, "claude-sonnet-5", "s1")
        else {
            unreachable!("record writes a request")
        };
        attempts[0].account_id = account.into();
        attempts[0].stop_reason = Some(stop_reason.into());
        attempts[0].refusal_category = category.map(String::from);
        parts.ledger.record(Record::Request {
            request,
            attempts,
            bodies,
        });
    }
    wait_json(
        &parts.app,
        &format!("/admin/requests?from={}", now - 2 * DAY),
        &cookie,
        |v| v["requests"].as_array().is_some_and(|rows| rows.len() == 7),
    )
    .await;
    let read = |query: String| {
        let app = parts.app.clone();
        let cookie = cookie.clone();
        async move {
            json(
                get(
                    &app,
                    &format!("/admin/analytics/refusal_categories{query}"),
                    Some(&cookie),
                )
                .await,
            )
            .await
        }
    };
    let rows = |body: &serde_json::Value| -> Vec<(String, u64)> {
        body["rows"]
            .as_array()
            .unwrap_or_else(|| panic!("a list of rows: {body}"))
            .iter()
            .map(|r| {
                (
                    r["category"].as_str().unwrap().to_string(),
                    r["requests"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    let pairs = |rows: &[(&str, u64)]| -> Vec<(String, u64)> {
        rows.iter().map(|(c, n)| (c.to_string(), *n)).collect()
    };
    let every = read(String::new()).await;
    assert_eq!(
        keys_in_order(&every),
        ["from", "to", "rows", "fallbacks"],
        "{every}"
    );
    assert_eq!(
        (every["from"].as_i64(), every["to"].as_i64()),
        (Some(now - DAY), Some(now)),
        "the default range is the trailing 24 hours"
    );
    assert_eq!(
        rows(&every),
        pairs(&[("harmful_request", 2), ("restricted_topic", 2), ("-", 1)]),
        "the largest count first and the category among equals, the other stop and the older refusal left out"
    );
    assert_eq!(
        every["rows"][0],
        serde_json::json!({"model": "claude-sonnet-5", "category": "harmful_request", "requests": 2}),
        "a row is its model, its category and its count"
    );
    let business = read("?range=24h&accounts=business".into()).await;
    assert_eq!(
        rows(&business),
        pairs(&[("harmful_request", 2), ("-", 1), ("restricted_topic", 1)]),
        "the account filter keeps the refusals its accounts served"
    );
    let wider = read(format!("?range={},{now}&accounts=business", now - 2 * DAY)).await;
    assert_eq!(
        (wider["from"].as_i64(), wider["to"].as_i64()),
        (Some(now - 2 * DAY), Some(now)),
        "a custom range answers its own bounds"
    );
    assert_eq!(
        rows(&wider),
        pairs(&[("harmful_request", 3), ("-", 1), ("restricted_topic", 1)]),
        "the wider range takes the older refusal in"
    );
    let bad = get(
        &parts.app,
        "/admin/analytics/refusal_categories?range=2d",
        Some(&cookie),
    )
    .await;
    assert_eq!(bad.status(), 400);
    assert_eq!(
        json(bad).await["error"],
        "range is 1h, 24h, 7d, 30d, or <from>,<to> in Unix milliseconds"
    );
}

/// Four refusals on `business` inside the default range, each with its caller's client label and user agent: version
/// 2.1.310 under the `cli` and the `sdk-cli` entrypoint, 2.1.311 under `cli`, and 2.1.309 under `claude-vscode`.
async fn refused_callers(parts: &common::Full, cookie: &str) {
    let now = common::NOW;
    let callers = [
        (
            "cli-310",
            "claude-code/cli",
            "claude-cli/2.1.310 (external, cli)",
            Some("harmful_request"),
        ),
        (
            "sdk-310",
            "claude-code/sdk-cli",
            "claude-cli/2.1.310 (external, sdk-cli)",
            Some("harmful_request"),
        ),
        (
            "cli-311",
            "claude-code/cli",
            "claude-cli/2.1.311 (external, cli)",
            Some("restricted_topic"),
        ),
        (
            "vscode-309",
            "claude-code/claude-vscode",
            "claude-cli/2.1.309 (external, claude-vscode)",
            None,
        ),
    ];
    for (hours, (id, client, user_agent, category)) in (1..).zip(callers) {
        let Record::Request {
            mut request,
            mut attempts,
            bodies,
        } = record(id, now - hours * HOUR, "claude-sonnet-5", "s1")
        else {
            unreachable!("record writes a request")
        };
        request.client = Some(client.into());
        request.user_agent = Some(user_agent.into());
        attempts[0].stop_reason = Some("refusal".into());
        attempts[0].refusal_category = category.map(String::from);
        parts.ledger.record(Record::Request {
            request,
            attempts,
            bodies,
        });
    }
    wait_json(
        &parts.app,
        &format!("/admin/requests?from={}", now - 24 * HOUR),
        cookie,
        |v| v["requests"].as_array().is_some_and(|rows| rows.len() == 4),
    )
    .await;
}

/// The count route's rows under `query`, each its category and its count.
async fn refusal_rows(parts: &common::Full, cookie: &str, query: &str) -> Vec<(String, u64)> {
    let body = json(
        get(
            &parts.app,
            &format!("/admin/analytics/refusal_categories?{query}"),
            Some(cookie),
        )
        .await,
    )
    .await;
    body["rows"]
        .as_array()
        .unwrap_or_else(|| panic!("a list of rows: {body}"))
        .iter()
        .map(|r| {
            (
                r["category"].as_str().unwrap().to_string(),
                r["requests"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn category_counts(rows: &[(&str, u64)]) -> Vec<(String, u64)> {
    rows.iter().map(|(c, n)| (c.to_string(), *n)).collect()
}

/// The console joins a list's patterns with a newline (`%0A`), since a raw agent carries a comma.
#[tokio::test]
async fn the_refusal_count_route_narrows_by_newline_joined_client_and_user_agent_patterns() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    refused_callers(&parts, &cookie).await;
    assert_eq!(
        refusal_rows(
            &parts,
            &cookie,
            "clients=claude-code/sdk-cli%0Aclaude-code/claude-vscode"
        )
        .await,
        category_counts(&[("-", 1), ("harmful_request", 1)]),
        "the rows either client pattern matches, the two `cli` rows left out"
    );
    assert_eq!(
        refusal_rows(
            &parts,
            &cookie,
            "user_agents=claude-cli/2.1.311%0Aclaude-cli/2.1.309"
        )
        .await,
        category_counts(&[("-", 1), ("restricted_topic", 1)]),
        "the rows either version matches, the two 2.1.310 rows left out"
    );
    assert_eq!(
        refusal_rows(&parts, &cookie, "user_agents=claude-cli/2.1.310").await,
        category_counts(&[("harmful_request", 2)]),
        "a version picked from the breakdown counts its refusals under both entrypoints"
    );
    assert_eq!(
        refusal_rows(
            &parts,
            &cookie,
            "clients=claude-code/cli&user_agents=claude-cli/2.1.310"
        )
        .await,
        category_counts(&[("harmful_request", 1)]),
        "the two lists conjoin"
    );
}

/// The groups partition the series' rows, a row no pattern matches falling under `other`, so they narrow nothing on
/// the count.
#[tokio::test]
async fn the_refusal_count_route_narrows_nothing_by_user_agent_groups() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    refused_callers(&parts, &cookie).await;
    assert_eq!(
        refusal_rows(
            &parts,
            &cookie,
            "user_agent_groups=claude-cli/2.1.311%0Aclaude-cli/2.1.309"
        )
        .await,
        category_counts(&[("harmful_request", 2), ("-", 1), ("restricted_topic", 1)]),
        "every refusal in range counts, the groups' patterns matching two of the four"
    );
}

#[tokio::test]
async fn the_refusal_count_route_refuses_a_pattern_list_past_the_bounds_in_each_of_its_three_lists()
{
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    for name in ["clients", "user_agent_groups", "user_agents"] {
        for patterns in [vec!["claude-cli/*"; 33].join("%0A"), "a".repeat(257)] {
            let refused = get(
                &parts.app,
                &format!("/admin/analytics/refusal_categories?{name}={patterns}"),
                Some(&cookie),
            )
            .await;
            assert_eq!(refused.status(), 400, "{name}");
            assert_eq!(
                json(refused).await["error"],
                "patterns are at most 256 characters, at most 32 of them",
                "{name}"
            );
        }
    }
}

#[tokio::test]
async fn the_unused_allowance_route_groups_each_subscription_accounts_weekly_resets_over_thirty_days(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    parts
        .store
        .insert_account(&AccountRow {
            label: "Second".into(),
            state_cause: StateCause::Paired,
            ..AccountRow::for_tests("second", AccountKind::Oauth)
        })
        .unwrap();
    for (id, document, tier) in [
        (
            "business",
            r#"{"organization":{"organization_type":"claude_max","rate_limit_tier":"default_claude_max_20x"}}"#,
            "default_claude_max_20x",
        ),
        (
            "second",
            r#"{"organization":{"organization_type":"claude_pro","rate_limit_tier":"default_claude_ai"}}"#,
            "default_claude_ai",
        ),
    ] {
        parts
            .store
            .set_profile(
                id,
                document,
                &phoebis_store::SubscriptionRow {
                    tier: Some(tier.into()),
                    ..phoebis_store::SubscriptionRow::default()
                },
            )
            .unwrap();
    }
    // `second`'s term ended five days ago, inside the week its last reading names.
    let end = now - 5 * DAY;
    parts
        .store
        .set_canceled("second", Cancellation::On { ends_at: Some(end) })
        .unwrap();
    parts.router.reload().await.unwrap();
    for (account, window, utilization_before, at, observed) in [
        ("business", "seven_day", 0.62, now - 20 * DAY, "sample"),
        ("business", "seven_day", 0.9, now - 13 * DAY, "clock"),
        ("business", "seven_day_fable", 0.3, now - 6 * DAY, "sample"),
        ("second", "seven_day", 0.4, now - 12 * DAY, "sample"),
        // Left out: a reset older than the default range, and an API key account's.
        ("business", "seven_day", 0.5, now - 40 * DAY, "sample"),
        ("direct", "seven_day", 0.1, now - 2 * DAY, "sample"),
    ] {
        parts
            .db
            .insert_event(&EventRecord {
                at,
                kind: "window_reset".into(),
                account_id: Some(account.into()),
                detail: Some(
                    serde_json::json!({
                        "window": window,
                        "utilization_before": utilization_before,
                        "reset_at": at,
                        "next_reset": at + 7 * DAY,
                        "observed": observed,
                    })
                    .to_string(),
                ),
                ..Default::default()
            })
            .unwrap();
    }
    parts
        .db
        .insert_samples(
            &[phoebis_ledger::QuotaSampleRecord {
                account_id: "second".into(),
                bucket: phoebis_ledger::bucket_of(end - DAY),
                window: "seven_day".into(),
                utilization: Some(0.8),
                reset_at: Some(end + 2 * DAY),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: end - DAY,
            }],
            None,
        )
        .unwrap();
    let read = |query: String| {
        let app = parts.app.clone();
        let cookie = cookie.clone();
        async move {
            json(
                get(
                    &app,
                    &format!("/admin/analytics/unused_allowance{query}"),
                    Some(&cookie),
                )
                .await,
            )
            .await
        }
    };
    let reset = |reset_at: i64, share_left: f64, observed_at: i64, source: &str| {
        serde_json::json!({
            "reset_at": reset_at,
            "share_left": share_left,
            "observed_at": observed_at,
            "source": source,
            "plan": null,
            "tier": null,
        })
    };
    let business = serde_json::json!({
        "account_id": "business",
        "plan": "max_20x",
        "tier": "default_claude_max_20x",
        "windows": [
            {
                "window": "seven_day",
                "resets": [
                    reset(now - 13 * DAY, 1.0 - 0.9, now - 13 * DAY, "clock"),
                    reset(now - 20 * DAY, 1.0 - 0.62, now - 20 * DAY, "sample"),
                ],
                "total_share_left": (1.0 - 0.9) + (1.0 - 0.62),
                "resets_counted": 2,
            },
            {
                "window": "seven_day_fable",
                "resets": [reset(now - 6 * DAY, 1.0 - 0.3, now - 6 * DAY, "sample")],
                "total_share_left": 1.0 - 0.3,
                "resets_counted": 1,
            },
        ],
    });
    let second = serde_json::json!({
        "account_id": "second",
        "plan": "pro",
        "tier": "default_claude_ai",
        "windows": [{
            "window": "seven_day",
            "resets": [
                reset(end, 1.0 - 0.8, end - DAY, "term_ended"),
                reset(now - 12 * DAY, 1.0 - 0.4, now - 12 * DAY, "sample"),
            ],
            "total_share_left": (1.0 - 0.8) + (1.0 - 0.4),
            "resets_counted": 2,
        }],
    });
    let every = read(String::new()).await;
    assert_eq!(keys_in_order(&every), ["from", "to", "accounts"], "{every}");
    assert_eq!(
        every,
        serde_json::json!({
            "from": now - 30 * DAY,
            "to": now,
            "accounts": [business, second],
        }),
        "the trailing 30 days by default, one entry per subscription account with a weekly reset in range, its plan \
         and tier from the registry, the term end read as a reset of the week it cut short"
    );
    assert_eq!(
        keys_in_order(&every["accounts"][0]),
        ["account_id", "plan", "tier", "windows"],
        "{every}"
    );
    let narrowed = read("?accounts=second".into()).await;
    assert_eq!(
        narrowed["accounts"],
        serde_json::json!([second]),
        "the account filter keeps the named accounts"
    );
    let billed = read("?accounts=direct".into()).await;
    assert_eq!(
        billed["accounts"],
        serde_json::json!([]),
        "an API key account has no weekly allowance, so naming it answers no account"
    );
    let wider = read(format!("?range={},{now}&accounts=business", now - 45 * DAY)).await;
    assert_eq!(
        (wider["from"].as_i64(), wider["to"].as_i64()),
        (Some(now - 45 * DAY), Some(now)),
        "a custom range answers its own bounds"
    );
    assert_eq!(
        wider["accounts"][0]["windows"][0]["resets_counted"], 3,
        "the wider range takes the older reset in"
    );
    let bad = get(
        &parts.app,
        "/admin/analytics/unused_allowance?range=2d",
        Some(&cookie),
    )
    .await;
    assert_eq!(bad.status(), 400);
    assert_eq!(
        json(bad).await["error"],
        "range is 1h, 24h, 7d, 30d, or <from>,<to> in Unix milliseconds"
    );
}

#[tokio::test]
async fn the_unused_allowance_route_answers_each_resets_plan_and_tier_and_null_on_a_term_end() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    // The account holds Ultra now, and the week before last ran under Max 5x.
    set_max_20x(&parts).await;
    let end = now - DAY;
    parts
        .store
        .set_canceled("business", Cancellation::On { ends_at: Some(end) })
        .unwrap();
    parts.router.reload().await.unwrap();
    for (utilization_before, at, observed, pair) in [
        (
            0.62,
            now - 3 * DAY,
            "sample",
            Some(("max_20x", "default_claude_max_20x")),
        ),
        (
            0.4,
            now - 10 * DAY,
            "clock",
            Some(("max_5x", "default_claude_max_5x")),
        ),
        (0.3, now - 17 * DAY, "sample", None),
    ] {
        let mut detail = serde_json::json!({
            "window": "seven_day",
            "utilization_before": utilization_before,
            "reset_at": at,
            "next_reset": at + 7 * DAY,
            "observed": observed,
        });
        if let Some((plan, tier)) = pair {
            detail["plan"] = plan.into();
            detail["tier"] = tier.into();
        }
        parts
            .db
            .insert_event(&EventRecord {
                at,
                kind: "window_reset".into(),
                account_id: Some("business".into()),
                detail: Some(detail.to_string()),
                ..Default::default()
            })
            .unwrap();
    }
    parts
        .db
        .insert_samples(
            &[phoebis_ledger::QuotaSampleRecord {
                account_id: "business".into(),
                bucket: phoebis_ledger::bucket_of(end - DAY),
                window: "seven_day".into(),
                utilization: Some(0.8),
                reset_at: Some(end + 2 * DAY),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: end - DAY,
            }],
            None,
        )
        .unwrap();
    let answer = json(
        get(
            &parts.app,
            "/admin/analytics/unused_allowance?accounts=business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let resets = &answer["accounts"][0]["windows"][0]["resets"];
    let pairs: Vec<_> = resets
        .as_array()
        .expect("the week's resets")
        .iter()
        .map(|reset| {
            (
                reset["source"].as_str().unwrap_or_default(),
                reset["plan"].clone(),
                reset["tier"].clone(),
            )
        })
        .collect();
    assert_eq!(
        pairs,
        [
            ("term_ended", serde_json::Value::Null, serde_json::Value::Null),
            (
                "sample",
                serde_json::json!("max_20x"),
                serde_json::json!("default_claude_max_20x")
            ),
            (
                "clock",
                serde_json::json!("max_5x"),
                serde_json::json!("default_claude_max_5x")
            ),
            ("sample", serde_json::Value::Null, serde_json::Value::Null),
        ],
        "each reset answers its event's pair, null where the event names none and on the term end: {answer}"
    );
    assert_eq!(
        keys_in_order(&resets[1]),
        [
            "reset_at",
            "share_left",
            "observed_at",
            "source",
            "plan",
            "tier"
        ],
        "{answer}"
    );
    assert_eq!(
        (
            &answer["accounts"][0]["plan"],
            &answer["accounts"][0]["tier"]
        ),
        (
            &serde_json::json!("max_20x"),
            &serde_json::json!("default_claude_max_20x")
        ),
        "the account entry keeps the account's current pair"
    );
}

/// Every account carries a saved end, and the router holds a weekly reading of each taken while the plan stood. The
/// first two carry a plan-ended flag a quarter hour after the end, the first's reading a millisecond before its flag,
/// so after its saved end, the second's at its flag. The third carries no flag, and its reading is half an hour past
/// its saved end.
#[tokio::test]
async fn a_term_ended_row_takes_the_pair_of_the_routers_reading_from_before_the_plan_ended_flag() {
    use common::patch;
    use phoebis_routing::{Report, UtilizationSample, WindowReading, WindowSource};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    let end = now - DAY;
    let flagged = end + 15 * 60_000;
    for body in [
        r#"{"id":"second","kind":"oauth","label":"Second"}"#,
        r#"{"id":"third","kind":"oauth","label":"Third"}"#,
    ] {
        let created = post(&parts.app, "/admin/accounts", body, Some(&cookie)).await;
        assert_eq!(created.status(), 201);
    }
    for (id, document, tier) in [
        (
            "business",
            r#"{"organization":{"organization_type":"claude_max","rate_limit_tier":"default_claude_max_20x"}}"#,
            "default_claude_max_20x",
        ),
        (
            "second",
            r#"{"organization":{"organization_type":"claude_pro","rate_limit_tier":"default_claude_ai"}}"#,
            "default_claude_ai",
        ),
        (
            "third",
            r#"{"organization":{"organization_type":"claude_max","rate_limit_tier":"default_claude_max_5x"}}"#,
            "default_claude_max_5x",
        ),
    ] {
        parts
            .store
            .set_profile(
                id,
                document,
                &phoebis_store::SubscriptionRow {
                    tier: Some(tier.into()),
                    ..phoebis_store::SubscriptionRow::default()
                },
            )
            .unwrap();
    }
    parts.router.reload().await.unwrap();
    for (id, observed_at, flag) in [
        ("business", flagged - 1, Some(flagged)),
        ("second", flagged, Some(flagged)),
        ("third", end + 30 * 60_000, None),
    ] {
        parts
            .router
            .report(Report::Sample {
                account_id: id.into(),
                sample: UtilizationSample::default().with(
                    "seven_day",
                    WindowReading {
                        utilization: 0.85,
                        reset: Some(end + 2 * DAY),
                        observed_at,
                        source: WindowSource::Poll,
                        plan: None,
                        tier: None,
                    },
                ),
                incarnation: 1,
                source_request_id: None,
            })
            .await;
        let saved = patch(
            &parts.app,
            &format!("/admin/accounts/{id}"),
            &format!(r#"{{"canceled":true,"subscription_ends_at":{end}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(saved.status(), 200);
        if let Some(at) = flag {
            assert!(parts.store.set_plan_ended(id, at).unwrap());
        }
        parts
            .db
            .insert_samples(
                &[phoebis_ledger::QuotaSampleRecord {
                    account_id: id.into(),
                    bucket: phoebis_ledger::bucket_of(end - DAY),
                    window: "seven_day".into(),
                    utilization: Some(0.8),
                    reset_at: Some(end + 2 * DAY),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at: end - DAY,
                }],
                None,
            )
            .unwrap();
    }
    parts.router.reload().await.unwrap();
    let answer = json(
        get(
            &parts.app,
            "/admin/analytics/unused_allowance",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let ended: Vec<_> = answer["accounts"]
        .as_array()
        .expect("the accounts")
        .iter()
        .map(|account| {
            let row = &account["windows"][0]["resets"][0];
            (
                account["account_id"].clone(),
                row["source"].clone(),
                row["plan"].clone(),
                row["tier"].clone(),
            )
        })
        .collect();
    assert_eq!(
        ended,
        [
            (
                serde_json::json!("business"),
                serde_json::json!("term_ended"),
                serde_json::json!("max_20x"),
                serde_json::json!("default_claude_max_20x"),
            ),
            (
                serde_json::json!("second"),
                serde_json::json!("term_ended"),
                serde_json::Value::Null,
                serde_json::Value::Null,
            ),
            (
                serde_json::json!("third"),
                serde_json::json!("term_ended"),
                serde_json::json!("max_5x"),
                serde_json::json!("default_claude_max_5x"),
            ),
        ],
        "a reading from before the flag hands its pair to the row, one at the flag hands none, and an account with no \
         flag hands its reading's pair whenever it was read: {answer}"
    );
}

#[tokio::test]
async fn a_trial_end_that_passed_in_range_ends_a_week_only_where_the_plan_ended_flag_followed_it() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    let trial_end = now - 10 * DAY;
    let document = serde_json::json!({
        "organization": {
            "organization_type": "claude_pro",
            "rate_limit_tier": "default_claude_ai",
            "claude_code_trial_ends_at": jiff::Timestamp::from_millisecond(trial_end).unwrap().to_string(),
        },
    })
    .to_string();
    parts
        .store
        .set_profile(
            "business",
            &document,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_ai".into()),
                trial_ends_at: Some(trial_end),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    parts.router.reload().await.unwrap();
    // The week open at the trial's end resets two days after it, and the plan carries on.
    let week_reset = trial_end + 2 * DAY;
    parts
        .db
        .insert_event(&EventRecord {
            at: week_reset,
            kind: "window_reset".into(),
            account_id: Some("business".into()),
            detail: Some(
                serde_json::json!({
                    "window": "seven_day",
                    "utilization_before": 0.6,
                    "reset_at": week_reset,
                    "next_reset": week_reset + 7 * DAY,
                    "observed": "sample",
                })
                .to_string(),
            ),
            ..Default::default()
        })
        .unwrap();
    let flagged = now - 5 * DAY;
    parts
        .db
        .insert_samples(
            &[
                (trial_end - DAY, 0.35, week_reset),
                (flagged - DAY, 0.25, week_reset + 7 * DAY),
            ]
            .map(|(observed_at, utilization, reset_at)| {
                phoebis_ledger::QuotaSampleRecord {
                    account_id: "business".into(),
                    bucket: phoebis_ledger::bucket_of(observed_at),
                    window: "seven_day".into(),
                    utilization: Some(utilization),
                    reset_at: Some(reset_at),
                    source: phoebis_ledger::SampleSource::Poll,
                    observed_at,
                }
            }),
            None,
        )
        .unwrap();
    let (app, cookie) = (&parts.app, cookie.as_str());
    let read = move || async move {
        json(get(app, "/admin/analytics/unused_allowance", Some(cookie)).await).await
    };
    let reset = |reset_at: i64, share_left: f64, observed_at: i64, source: &str| {
        serde_json::json!({
            "reset_at": reset_at,
            "share_left": share_left,
            "observed_at": observed_at,
            "source": source,
            "plan": null,
            "tier": null,
        })
    };
    let carried_on = read().await;
    assert_eq!(
        carried_on["accounts"],
        serde_json::json!([{
            "account_id": "business",
            "plan": "pro",
            "tier": "default_claude_ai",
            "windows": [{
                "window": "seven_day",
                "resets": [reset(week_reset, 1.0 - 0.6, week_reset, "sample")],
                "total_share_left": 1.0 - 0.6,
                "resets_counted": 1,
            }],
        }]),
        "a trial end that passed while the plan carried on ends no week, and the later reset stays"
    );
    parts.store.set_plan_ended("business", flagged).unwrap();
    parts.router.reload().await.unwrap();
    let ended = read().await;
    assert_eq!(
        ended["accounts"][0]["windows"],
        serde_json::json!([{
            "window": "seven_day",
            "resets": [
                reset(flagged, 1.0 - 0.25, flagged - DAY, "term_ended"),
                reset(week_reset, 1.0 - 0.6, week_reset, "sample"),
            ],
            "total_share_left": (1.0 - 0.25) + (1.0 - 0.6),
            "resets_counted": 2,
        }]),
        "the plan-ended flag ends the week it falls in at the flag's instant"
    );
}

/// A term that ended before the range still drops the resets announced after it. The clock walk announces the reset of
/// the week the stored reading names two days after the end, and a range that starts a day past the end lists no
/// entry for the account, while the 30-day range that holds the end lists the `term_ended` row in its place.
#[tokio::test]
async fn a_term_end_before_the_range_still_drops_the_resets_after_it() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    let end = now - 3 * DAY;
    parts
        .store
        .set_canceled("business", Cancellation::On { ends_at: Some(end) })
        .unwrap();
    parts.router.reload().await.unwrap();
    let week_reset = end + 2 * DAY;
    parts
        .db
        .insert_samples(
            &[phoebis_ledger::QuotaSampleRecord {
                account_id: "business".into(),
                bucket: phoebis_ledger::bucket_of(end - DAY),
                window: "seven_day".into(),
                utilization: Some(0.8),
                reset_at: Some(week_reset),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: end - DAY,
            }],
            None,
        )
        .unwrap();
    parts
        .db
        .insert_event(&EventRecord {
            at: week_reset,
            kind: "window_reset".into(),
            account_id: Some("business".into()),
            detail: Some(
                serde_json::json!({
                    "window": "seven_day",
                    "utilization_before": 0.8,
                    "reset_at": week_reset,
                    "next_reset": null,
                    "observed": "clock",
                })
                .to_string(),
            ),
            ..Default::default()
        })
        .unwrap();
    let read = |query: String| {
        let app = parts.app.clone();
        let cookie = cookie.clone();
        async move {
            json(
                get(
                    &app,
                    &format!("/admin/analytics/unused_allowance{query}"),
                    Some(&cookie),
                )
                .await,
            )
            .await
        }
    };
    let after_end = read(format!("?range={},{now}", end + DAY)).await;
    assert_eq!(
        after_end["accounts"],
        serde_json::json!([]),
        "a range that starts a day past the end lists no reset of the ended account: {after_end}"
    );
    let thirty = read(String::new()).await;
    assert_eq!(
        (
            &thirty["accounts"][0]["account_id"],
            &thirty["accounts"][0]["windows"],
        ),
        (
            &serde_json::json!("business"),
            &serde_json::json!([{
                "window": "seven_day",
                "resets": [{
                    "reset_at": end,
                    "share_left": 1.0 - 0.8,
                    "observed_at": end - DAY,
                    "source": "term_ended",
                    "plan": null,
                    "tier": null,
                }],
                "total_share_left": 1.0 - 0.8,
                "resets_counted": 1,
            }]),
        ),
        "the 30-day range holds the end and lists its row in place of the clock reset: {thirty}"
    );
}

#[tokio::test]
async fn a_canceled_end_still_ahead_of_now_ends_no_week_in_a_range_that_reaches_past_it() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    const DAY: i64 = 24 * HOUR;
    let end = now + 3 * HOUR;
    parts
        .store
        .set_canceled("business", Cancellation::On { ends_at: Some(end) })
        .unwrap();
    parts.router.reload().await.unwrap();
    let reset_at = now - 3 * DAY;
    parts
        .db
        .insert_event(&EventRecord {
            at: reset_at,
            kind: "window_reset".into(),
            account_id: Some("business".into()),
            detail: Some(
                serde_json::json!({
                    "window": "seven_day",
                    "utilization_before": 0.5,
                    "reset_at": reset_at,
                    "next_reset": reset_at + 7 * DAY,
                    "observed": "sample",
                })
                .to_string(),
            ),
            ..Default::default()
        })
        .unwrap();
    // A reading of the week the end will cut short.
    parts
        .db
        .insert_samples(
            &[phoebis_ledger::QuotaSampleRecord {
                account_id: "business".into(),
                bucket: phoebis_ledger::bucket_of(now - DAY),
                window: "seven_day".into(),
                utilization: Some(0.7),
                reset_at: Some(reset_at + 7 * DAY),
                source: phoebis_ledger::SampleSource::Poll,
                observed_at: now - DAY,
            }],
            None,
        )
        .unwrap();
    let answer = json(
        get(
            &parts.app,
            &format!(
                "/admin/analytics/unused_allowance?range={},{}",
                now - 30 * DAY,
                now + DAY / 2
            ),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            &answer["accounts"][0]["account_id"],
            &answer["accounts"][0]["windows"],
        ),
        (
            &serde_json::json!("business"),
            &serde_json::json!([{
                "window": "seven_day",
                "resets": [{
                    "reset_at": reset_at,
                    "share_left": 1.0 - 0.5,
                    "observed_at": reset_at,
                    "source": "sample",
                    "plan": null,
                    "tier": null,
                }],
                "total_share_left": 1.0 - 0.5,
                "resets_counted": 1,
            }]),
        ),
        "an end past `now` ends no week yet, though the range reaches past it: {answer}"
    );
}

#[tokio::test]
async fn a_fast_answer_moves_a_subscription_groups_dollars_and_no_share() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    set_max_20x(&parts).await;
    let mut fast = record("fast-1", common::NOW - HOUR, "claude-opus-5", "s1");
    if let Record::Request { attempts, .. } = &mut fast {
        attempts[0].input_tokens = Some(1_000_000);
        attempts[0].output_tokens = None;
        attempts[0].speed = Some("fast".into());
    }
    parts.ledger.record(fast);
    let burn_url = "/admin/analytics/burn?range=24h&group_by=account";
    let burn = wait_json(&parts.app, burn_url, &cookie, |v| {
        v["points"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["group"] == "business" && p["uncached_tokens"].as_u64().unwrap_or(0) > 0)
    })
    .await;
    let point = burn["points"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["group"] == "business" && p["uncached_tokens"].as_u64().unwrap_or(0) > 0)
        .cloned()
        .unwrap();
    // A million tokens at the fast cell's price per million read that price in dollars.
    let fast_input = phoebis_ledger::PriceRevisions::shipped()
        .in_force(common::NOW)
        .price_at("claude-opus-5", phoebis_ledger::Speed::Fast, 1_000_000)
        .unwrap()
        .input;
    assert!(
        (point["usd"].as_f64().unwrap() - fast_input).abs() < 1e-9,
        "a million Opus 5 input tokens served fast read the fast cell in dollars: {point}"
    );
    assert_eq!(
        (
            &point["unit"],
            &point["five_hour_share"],
            &point["seven_day_share"],
        ),
        (
            &serde_json::json!("window_share"),
            &serde_json::json!(0.0),
            &serde_json::json!(0.0),
        ),
        "the account still charts in its window unit at a zero share, so it reads as priced beside its dollars: \
         {point}"
    );
    assert_eq!(
        (&point["equivalent_by_tier"][PRO], &point["unpriced"]),
        (&serde_json::json!(0.0), &serde_json::json!(false)),
        "a bucket with tokens and no plan row reads a zero Pro-week figure: {point}"
    );
}

/// A usage-based seat spends dollars at the API rates and draws no plan window, so its burn group charts in `usd` as an
/// API key account's does.
#[tokio::test]
async fn a_usage_based_seats_burn_group_charts_in_dollars() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .set_profile(
            "business",
            r#"{"organization":{"rate_limit_tier":"default_claude_zero","seat_tier":"enterprise_usage_based"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_zero".into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    parts.router.reload().await.unwrap();
    parts.ledger.record(record(
        "burn-seat",
        common::NOW - HOUR,
        "claude-opus-5-5",
        "s1",
    ));
    common::landed(&parts, "burn-seat").await;
    let burn = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let units: std::collections::BTreeSet<&str> = burn["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["group"] == "business")
        .filter_map(|p| p["unit"].as_str())
        .collect();
    assert_eq!(
        units,
        std::collections::BTreeSet::from(["usd"]),
        "the seat's group charts in dollars: {burn}"
    );
}

/// An account the registry does not hold charts in the unit its rows' recorded funding names: the window share where a
/// row with a token was plan-funded, though an earlier row was billed, and dollars where every row was billed. A
/// session grouping that names the account reads its unit the same way.
#[tokio::test]
async fn an_unregistered_accounts_burn_group_takes_its_unit_from_its_rows_funding() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let on = |id: &str, at: i64, account: &str, overage: bool, session: &str| {
        let mut row = record(id, at, "claude-sonnet-5-5", session);
        if let Record::Request { attempts, .. } = &mut row {
            attempts[0].account_id = account.into();
            attempts[0].overage_in_use = overage.then_some(true);
        }
        row
    };
    parts.ledger.record(on(
        "gone-overage",
        now - 2 * HOUR,
        "gone-plan",
        true,
        "s-gone",
    ));
    parts
        .ledger
        .record(on("gone-plan", now - HOUR, "gone-plan", false, "s-gone"));
    parts.ledger.record(on(
        "gone-billed",
        now - HOUR,
        "gone-billed",
        true,
        "s-billed",
    ));
    for id in ["gone-overage", "gone-plan", "gone-billed"] {
        common::landed(&parts, id).await;
    }
    let units = |burn: &serde_json::Value, group: &str| -> std::collections::BTreeSet<String> {
        burn["points"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["group"] == group)
            .map(|p| p["unit"].to_string())
            .collect()
    };
    let by_account = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            units(&by_account, "gone-plan"),
            units(&by_account, "gone-billed")
        ),
        (
            std::collections::BTreeSet::from([r#""window_share""#.to_string()]),
            std::collections::BTreeSet::from([r#""usd""#.to_string()])
        ),
        "the plan-funded account's group and the billed one's: {by_account}"
    );
    let by_session = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=session&accounts=gone-plan",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        units(&by_session, "s-gone"),
        std::collections::BTreeSet::from([r#""window_share""#.to_string()]),
        "the session holding the plan-funded request: {by_session}"
    );
}

/// A cached Sonnet 5.5 request and a probe on `business`, and a `direct` request, an hour ago.
fn share_rows() -> Vec<Record> {
    let at = common::NOW - HOUR;
    let mut cached = record("share-cached", at, "claude-sonnet-5-5", "s1");
    if let Record::Request { attempts, .. } = &mut cached {
        attempts[0].cache_read_tokens = Some(10_000);
    }
    let mut probe = record("share-probe", at, "claude-sonnet-5-5", "s1");
    if let Record::Request {
        request, attempts, ..
    } = &mut probe
    {
        request.kind = "probe".into();
        attempts[0].input_tokens = None;
        attempts[0].output_tokens = None;
        attempts[0].cache_read_tokens = Some(2_000);
    }
    let mut direct = record("share-direct", at, "claude-sonnet-5-5", "s2");
    if let Record::Request { attempts, .. } = &mut direct {
        attempts[0].account_id = "direct".into();
        attempts[0].account_kind = AccountKind::ApiKey;
    }
    vec![cached, probe, direct]
}

/// An overage row, a fast row and a plan row on `business`, a `direct` row, and a plan row on an account the
/// registry does not hold, an hour ago.
fn funded_rows() -> Vec<Record> {
    let at = common::NOW - HOUR;
    let mut overage = record("fund-overage", at, "claude-sonnet-5-5", "s1");
    if let Record::Request { attempts, .. } = &mut overage {
        attempts[0].overage_in_use = Some(true);
    }
    let mut fast = record("fund-fast", at, "claude-sonnet-5-5", "s1");
    if let Record::Request { attempts, .. } = &mut fast {
        attempts[0].speed = Some("fast".into());
    }
    let mut direct = record("fund-direct", at, "claude-sonnet-5-5", "s2");
    if let Record::Request { attempts, .. } = &mut direct {
        attempts[0].account_id = "direct".into();
        attempts[0].account_kind = AccountKind::ApiKey;
    }
    let plan = record("fund-plan", at, "claude-sonnet-5-5", "s1");
    let mut gone = record("fund-gone", at, "claude-sonnet-5-5", "s3");
    if let Record::Request { attempts, .. } = &mut gone {
        attempts[0].account_id = "gone".into();
    }
    vec![overage, fast, direct, plan, gone]
}

fn row_of<'a>(body: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    body["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == key)
        .unwrap_or_else(|| panic!("a row for {key}: {body}"))
}

/// Each row's key and request count, in the route's order.
fn request_counts(body: &serde_json::Value) -> Vec<(String, u64)> {
    body["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["key"].as_str().unwrap().to_string(),
                r["requests"].as_u64().unwrap(),
            )
        })
        .collect()
}

const SHARE_MEMBERS: [&str; 3] = ["cost_shares", "plan_output_tokens", "plan_requests"];

/// The share member alone: the plan-funded counts beside it answer under every grouping.
const SHARES: [&str; 1] = ["cost_shares"];

fn positive(v: &serde_json::Value) -> bool {
    v.as_f64().is_some_and(|x| x > 0.0)
}

#[tokio::test]
async fn the_breakdown_answers_shares_for_an_oauth_group_under_the_account_grouping_and_null_elsewhere(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    set_max_20x(&parts).await;
    for row in share_rows() {
        parts.ledger.record(row);
    }
    for id in ["share-cached", "share-probe", "share-direct"] {
        common::landed(&parts, id).await;
    }
    let url = "/admin/analytics/breakdown?range=24h&group_by=account";
    let body = json(get(&parts.app, url, Some(&cookie)).await).await;
    let business = row_of(&body, "business");
    assert!(
        positive(&business["cost_shares"]["five_hour"])
            && positive(&business["cost_shares"]["seven_day"])
            && business["cost_shares"]
                .as_object()
                .is_some_and(|m| m.len() == 2),
        "a Sonnet account prices the two shared windows and no week of its own: {business}"
    );
    assert_eq!(
        business["kept_warm"].as_object().map(|kept| kept
            .keys()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>()),
        Some(std::collections::BTreeSet::from([
            "plan_requests",
            "plan_tokens_1h",
            "plan_tokens_5m",
            "requests",
            "tokens_1h",
            "tokens_5m"
        ])),
        "the kept-warm requests and their tokens per TTL, each beside its plan-funded part, with no sum: {business}"
    );
    assert_eq!(
        (&business["plan_requests"], &business["plan_output_tokens"]),
        (&serde_json::json!(1), &serde_json::json!(100)),
        "the probe row stays out of the request side by default: {business}"
    );
    let with_probes = json(
        get(
            &parts.app,
            &format!("{url}&include_probes=true"),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        row_of(&with_probes, "business")["plan_requests"],
        2,
        "and joins it under include_probes: {with_probes}"
    );
    let direct = row_of(&body, "direct");
    for member in SHARES {
        assert!(
            null_field(direct, member),
            "an api_key group answers {member} null: {direct}"
        );
    }
    assert_eq!(
        (&direct["plan_requests"], &direct["plan_output_tokens"]),
        (&serde_json::json!(0), &serde_json::json!(0)),
        "and counts no plan-funded request: {direct}"
    );
    let by_model = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=model",
            Some(&cookie),
        )
        .await,
    )
    .await;
    for row in by_model["rows"].as_array().unwrap() {
        for member in SHARES {
            assert!(
                null_field(row, member),
                "a model spans accounts, so with no filter naming one it answers {member} null: {row}"
            );
        }
    }
    let sonnet = row_of(&by_model, "claude-sonnet-5-5");
    assert_eq!(
        (&sonnet["plan_requests"], &sonnet["plan_output_tokens"]),
        (&serde_json::json!(1), &serde_json::json!(100)),
        "the plan-funded counts answer under every grouping: {sonnet}"
    );
    assert!(
        positive(&sonnet["cost_equivalent"]) && positive(&sonnet["billed_usd"]),
        "the plan row's figure and the api_key row's dollars answer beside today's members: {sonnet}"
    );
    let one_account = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=model&accounts=business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let named = row_of(&one_account, "claude-sonnet-5-5");
    assert!(
        positive(&named["cost_shares"]["five_hour"]),
        "a filter naming one account answers the shares under the model grouping: {named}"
    );
    for member in SHARES {
        assert_eq!(
            named[member], business[member],
            "the one account's model row answers the account row's {member}, its rows the same: {named} vs \
             {business}"
        );
    }
}

#[tokio::test]
async fn the_series_points_carry_the_same_shares_per_bucket() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    set_max_20x(&parts).await;
    for row in share_rows() {
        parts.ledger.record(row);
    }
    for id in ["share-cached", "share-probe", "share-direct"] {
        common::landed(&parts, id).await;
    }
    let breakdown = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let series = json(
        get(
            &parts.app,
            "/admin/analytics/series?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let point = series["points"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|p| {
            p["groups"]
                .as_array()
                .unwrap()
                .iter()
                .find(|g| g["key"] == "business")
        })
        .unwrap_or_else(|| panic!("a bucket carries the business group: {series}"));
    let business = row_of(&breakdown, "business");
    for member in SHARE_MEMBERS {
        assert_eq!(
            point[member], business[member],
            "the bucket's {member} is the breakdown row's: {point} vs {business}"
        );
    }
    assert!(
        positive(&point["cost_shares"]["five_hour"]),
        "and it is priced: {point}"
    );
    let model_group = |by_model: &serde_json::Value| {
        by_model["points"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|p| {
                p["groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["key"] == "claude-sonnet-5-5")
                    .cloned()
            })
            .unwrap_or_else(|| panic!("a bucket carries the model's group: {by_model}"))
    };
    let unfiltered = model_group(
        &json(
            get(
                &parts.app,
                "/admin/analytics/series?range=24h&group_by=model",
                Some(&cookie),
            )
            .await,
        )
        .await,
    );
    let named = model_group(
        &json(
            get(
                &parts.app,
                "/admin/analytics/series?range=24h&group_by=model&accounts=business",
                Some(&cookie),
            )
            .await,
        )
        .await,
    );
    for member in SHARES {
        assert!(
            null_field(&unfiltered, member),
            "a model spans accounts, so with no filter naming one its bucket answers {member} null: {unfiltered}"
        );
        assert_eq!(
            named[member], point[member],
            "a filter naming one account answers the account bucket's {member} under the model grouping: {named} \
             vs {point}"
        );
    }
}

/// The one request arrives at the start of the hour 7,200 in Unix seconds, and its answer lists no block. The first
/// range starts at the hour after it, the second at its own hour.
#[tokio::test]
async fn the_series_names_the_first_whole_hour_of_its_reported_count_whatever_the_range() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let mut row = record("r", 7_200_000, "claude-sonnet-5", "s1");
    if let Record::Request { attempts, .. } = &mut row {
        attempts[0].input_transformations = Some(Default::default());
    }
    parts.ledger.record(row);
    common::landed(&parts, "r").await;
    for range in ["10800000,18000000", "7200000,18000000"] {
        let series = json(
            get(
                &parts.app,
                &format!("/admin/analytics/series?range={range}"),
                Some(&cookie),
            )
            .await,
        )
        .await;
        assert_eq!(
            series["input_transformations_reported_from"], 10_800_000,
            "the range {range}: {series}"
        );
    }
}

/// The partition is recorded with each row, so the registry's later state moves no dollar between the two sides: the
/// api_key account's row stays billed once the account is deleted and once its id comes back as an oauth account.
#[tokio::test]
async fn the_funding_partition_holds_when_an_api_key_account_is_deleted_and_its_id_recreated_as_oauth(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    for row in funded_rows() {
        parts.ledger.record(row);
    }
    for id in [
        "fund-overage",
        "fund-fast",
        "fund-direct",
        "fund-plan",
        "fund-gone",
    ] {
        common::landed(&parts, id).await;
    }
    let read = |funding: &str| {
        let url =
            format!("/admin/analytics/breakdown?range=24h&group_by=account&funding={funding}");
        let (app, cookie) = (&parts.app, &cookie);
        async move { request_counts(&json(get(app, &url, Some(cookie)).await).await) }
    };
    let partition = || async { (read("billed").await, read("plan").await) };
    let recorded = partition().await;
    assert_eq!(
        recorded,
        (
            vec![("business".to_string(), 2), ("direct".to_string(), 1)],
            vec![("business".to_string(), 1), ("gone".to_string(), 1)]
        ),
        "the partition as the rows were recorded"
    );
    let every = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        request_counts(&every),
        [
            ("business".to_string(), 3),
            ("direct".to_string(), 1),
            ("gone".to_string(), 1)
        ],
        "all five rows, the one of the account the registry no longer holds among them: {every}"
    );
    assert_eq!(
        delete(&parts.app, "/admin/accounts/direct", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        partition().await,
        recorded,
        "a deleted account's rows keep their funding"
    );
    parts
        .store
        .insert_account(&AccountRow {
            label: "Direct again".into(),
            state: AccountState::Unpaired,
            ..AccountRow::for_tests("direct", AccountKind::Oauth)
        })
        .unwrap();
    assert_eq!(
        partition().await,
        recorded,
        "an id recreated as an oauth account keeps its api_key rows billed"
    );
}

#[tokio::test]
async fn an_unknown_funding_value_is_refused() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    for route in ["breakdown", "series"] {
        let refused = get(
            &parts.app,
            &format!("/admin/analytics/{route}?range=24h&funding=credits"),
            Some(&cookie),
        )
        .await;
        assert_eq!(refused.status(), 400, "{route}");
        let error = json(refused).await["error"].clone();
        assert!(
            error
                .as_str()
                .is_some_and(|text| text.starts_with("funding: ")),
            "{route}: the route's error body names the parameter: {error}"
        );
    }
}

#[tokio::test]
async fn the_burn_route_ranks_sessions_by_tokens_and_prices_each_by_its_accounts_kind() {
    let parts = common::admin_parts_full_test_tables(None).await;
    let cookie = login(&parts.app, "admin-secret").await;
    // A tier on file, so the shares the session grouping leaves null are the grouping's and not a missing tier's.
    set_max_20x(&parts).await;
    let now = common::NOW;
    let session_request =
        |id: &str, at: i64, session: &str, account: &str, input: u64, output: u64| {
            Record::Request {
                request: RequestRecord {
                    id: id.into(),
                    received_at: at,
                    finished_at: Some(at + 500),
                    key_id: Some("desktop".into()),
                    pool_id: Some("main".into()),
                    session_id: Some(session.into()),
                    model: "claude-sonnet-5-5".into(),
                    canonical_model: "claude-sonnet-5-5".into(),
                    kind: "inference".into(),
                    origin: "client".into(),
                    status: Some(200),
                    outcome: "succeeded".into(),
                    attempts: 1,
                    ..Default::default()
                },
                attempts: vec![AttemptRecord {
                    request_id: id.into(),
                    attempt: 1,
                    account_id: account.into(),
                    account_kind: if account == "business" {
                        AccountKind::Oauth
                    } else {
                        AccountKind::ApiKey
                    },
                    started_at: at,
                    outcome: "succeeded".into(),
                    input_tokens: Some(input),
                    output_tokens: Some(output),
                    ..Default::default()
                }],
                bodies: None,
            }
        };
    // The most tokens, split an hour apart so the series carries it in two buckets. Each attempt's counts price to
    // nonzero dollars too, so the assertion below proves the oauth branch ignores them rather than merely never
    // having seen a value to add.
    parts.ledger.record(session_request(
        "r-big-1",
        now - HOUR - 100,
        "s-big",
        "business",
        2_000,
        200,
    ));
    parts.ledger.record(session_request(
        "r-big-2",
        now - 100,
        "s-big",
        "business",
        2_000,
        200,
    ));
    // Fewer tokens than "s-big", more than "s-small", on an api_key account.
    parts.ledger.record(session_request(
        "r-mid",
        now - 100,
        "s-mid",
        "direct",
        1_000,
        100,
    ));
    // The fewest tokens: last in the ranking.
    parts.ledger.record(session_request(
        "r-small",
        now - 100,
        "s-small",
        "business",
        10,
        1,
    ));
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("r-mid").await.unwrap()
    })
    .await;
    let burn = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=session",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let points = burn["points"].as_array().unwrap();
    let first_index = |group: &str| {
        points
            .iter()
            .position(|p| p["group"] == group)
            .unwrap_or_else(|| panic!("{group} is not in the ranked sessions: {points:?}"))
    };
    assert!(
        first_index("s-big") < first_index("s-mid")
            && first_index("s-mid") < first_index("s-small"),
        "ranked by tokens, most first: {points:?}"
    );
    let big_buckets: Vec<serde_json::Value> = points
        .iter()
        .filter(|p| p["group"] == "s-big" && p["uncached_tokens"].as_u64().unwrap_or(0) > 0)
        .cloned()
        .collect();
    assert_eq!(
        big_buckets.len(),
        2,
        "the hour-apart attempts land in two different buckets: {points:?}"
    );
    assert!(
        big_buckets.iter().all(|p| p["usd"].as_f64() == Some(0.0)),
        "an oauth session spends no dollars: {big_buckets:?}"
    );
    let mid_point = points
        .iter()
        .find(|p| p["group"] == "s-mid" && p["usd"].as_f64().unwrap_or(0.0) > 0.0)
        .unwrap_or_else(|| panic!("s-mid's bucket carries its dollar price: {points:?}"));
    assert_eq!(mid_point["uncached_tokens"].as_u64(), Some(1_000));
    // The attempt's 1,000 input and 100 output tokens of Sonnet 5.5 at the test list's $6 and $30 a million.
    let mid_usd = 0.009;
    assert!(
        (mid_point["usd"].as_f64().unwrap() - mid_usd).abs() < 1e-12,
        "s-mid's bucket reads its attempt's dollars at read time: {mid_point} vs {mid_usd}"
    );
    assert_eq!(
        &mid_point["equivalent_by_tier"][PRO],
        &serde_json::json!(0.0),
        "an api_key session draws no plan window: {mid_point}"
    );
    // A session can move between upstreams, and shares of different accounts' windows do not add.
    assert!(
        points.iter().all(|p| null_field(p, "five_hour_share")
            && null_field(p, "seven_day_share")
            && null_field(p, "unit")),
        "the session grouping answers no share with no filter naming one account, a tier on file or not: \
         {points:?}"
    );
    let one_account = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=session&accounts=business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let named = one_account["points"].as_array().unwrap();
    assert!(
        named.iter().all(|p| p["group"] != "s-mid"),
        "the sessions rank by the named account's attempts alone: {one_account}"
    );
    // Each s-big attempt's 2,000 input and 200 output tokens of Sonnet 5.5 at the test weight 2 are
    // 2 * (2,000 + 200 * 10) = 8,000 units: 80 of Ultra's 100 on the 5-hour window and 8 of its 1,000 on the week,
    // outside the weekday peak band on the rig's Sunday, and 160 of the Pro tier's 50 on the week.
    let (five_hour, seven_day, figure) = (80.0, 8.0, 160.0);
    for started in [now - HOUR - 100, now - 100] {
        let bucket_of = |points: &[serde_json::Value]| {
            points
                .iter()
                .find(|p| {
                    p["group"] == "s-big" && p["at"] == phoebis_ledger::hour_of(started) * 1_000
                })
                .cloned()
                .unwrap_or_else(|| panic!("s-big's bucket of {started}: {points:?}"))
        };
        let any = bucket_of(points);
        assert!(
            close_to(&any["equivalent_by_tier"][PRO], figure),
            "a session's bucket reads its attempt's Pro-week figure with no account named: {any}"
        );
        let one = bucket_of(named);
        assert!(
            one["unit"] == "window_share"
                && close_to(&one["five_hour_share"], five_hour)
                && close_to(&one["seven_day_share"], seven_day),
            "with one account named, the bucket reads the shares of the tier its attempt recorded: {one}"
        );
    }
}

#[tokio::test]
async fn the_burn_key_grouping_names_the_live_holder_by_its_id_and_an_earlier_one_by_its_generation(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let generation = common::generation(&parts.store, "desktop");
    let earlier = generation - 1;
    let at = common::NOW - HOUR;
    parts.ledger.record(record_at(
        "key-live",
        at,
        "claude-sonnet-5-5",
        "s1",
        generation,
    ));
    parts.ledger.record(record_at(
        "key-earlier",
        at,
        "claude-sonnet-5-5",
        "s2",
        earlier,
    ));
    for id in ["key-live", "key-earlier"] {
        common::landed(&parts, id).await;
    }
    let burn = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=key",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let tokens: std::collections::BTreeMap<String, u64> = burn["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["tokens"].as_u64().unwrap_or(0) > 0)
        .map(|p| {
            (
                p["group"].as_str().unwrap().to_string(),
                p["tokens"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        tokens,
        std::collections::BTreeMap::from([
            ("desktop".to_string(), 1_100),
            (format!("desktop@{earlier}"), 1_100),
        ]),
        "the key that holds the id now reads under the id and an earlier holder under its generation"
    );
}

/// Each burn group's tokens summed over its points, the groups with none left out.
fn burn_tokens(burn: &serde_json::Value) -> std::collections::BTreeMap<String, u64> {
    let mut tokens = std::collections::BTreeMap::new();
    for p in burn["points"].as_array().unwrap() {
        let n = p["tokens"].as_u64().unwrap();
        if n > 0 {
            *tokens
                .entry(p["group"].as_str().unwrap().to_string())
                .or_default() += n;
        }
    }
    tokens
}

#[tokio::test]
async fn the_burn_route_reads_the_named_pools_rows_alone() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let at = common::NOW - HOUR;
    // 1,000 input and 100 output tokens under the key `desktop` in the pool `main`, and 2,100 under another key in
    // another pool.
    parts
        .ledger
        .record(record("pool-main", at, "claude-sonnet-5-5", "s1"));
    let mut side = record("pool-side", at, "claude-sonnet-5-5", "s2");
    if let Record::Request {
        request, attempts, ..
    } = &mut side
    {
        request.key_id = Some("laptop".into());
        request.pool_id = Some("side".into());
        attempts[0].input_tokens = Some(2_000);
    }
    parts.ledger.record(side);
    for id in ["pool-main", "pool-side"] {
        common::landed(&parts, id).await;
    }
    let burn = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=account&pools=main",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        burn_tokens(&burn),
        std::collections::BTreeMap::from([("business".to_string(), 1_100)]),
        "the pool main's request alone: {burn}"
    );
}

/// A bare key id reads the key that holds the id now, as the breakdown's selector does, and an id no live key holds
/// reads no group rather than every key's.
#[tokio::test]
async fn a_bare_key_id_on_the_burn_route_reads_the_live_holder_and_an_unheld_id_no_group() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let generation = common::generation(&parts.store, "desktop");
    let at = common::NOW - HOUR;
    // 1,100 tokens of the live holder, and 2,100 of the key that held the id before it.
    parts.ledger.record(record_at(
        "key-live",
        at,
        "claude-sonnet-5-5",
        "s1",
        generation,
    ));
    let mut earlier = record_at("key-earlier", at, "claude-sonnet-5-5", "s2", generation - 1);
    if let Record::Request { attempts, .. } = &mut earlier {
        attempts[0].input_tokens = Some(2_000);
    }
    parts.ledger.record(earlier);
    for id in ["key-live", "key-earlier"] {
        common::landed(&parts, id).await;
    }
    let live = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=account&keys=desktop",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        burn_tokens(&live),
        std::collections::BTreeMap::from([("business".to_string(), 1_100)]),
        "the live holder's request alone: {live}"
    );
    let unheld = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=account&keys=laptop",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        unheld["points"],
        serde_json::json!([]),
        "an id no live key holds reads no group: {unheld}"
    );
}

#[tokio::test]
async fn the_breakdown_and_the_series_label_an_earlier_key_deleted_and_the_empty_model_no_model() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let earlier = common::generation(&parts.store, "desktop") - 60_000;
    let at = common::NOW - HOUR;
    parts.ledger.record(record_at(
        "label-earlier",
        at,
        "claude-sonnet-5-5",
        "s1",
        earlier,
    ));
    // A request the router rejected before routing names no model and no attempt.
    let mut rejected = record("label-rejected", at, "", "s2");
    if let Record::Request {
        request, attempts, ..
    } = &mut rejected
    {
        request.outcome = "rejected".into();
        request.status = Some(400);
        request.attempts = 0;
        attempts.clear();
    }
    parts.ledger.record(rejected);
    for id in ["label-earlier", "label-rejected"] {
        common::landed(&parts, id).await;
    }
    let earlier_key = format!("desktop@{earlier}");
    let group_in = |series: &serde_json::Value, key: &str| -> serde_json::Value {
        series["points"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|p| {
                p["groups"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| g["key"] == key)
                    .cloned()
            })
            .unwrap_or_else(|| panic!("a bucket carries the group {key}: {series}"))
    };
    let by_key = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=key",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let row = row_of(&by_key, &earlier_key);
    assert_eq!(
        (&row["label"], &row["key_id"], &row["key_created_at"]),
        (
            &serde_json::json!("desktop (deleted)"),
            &serde_json::json!("desktop"),
            &serde_json::json!(earlier)
        ),
        "an earlier holder reads deleted, its creation instant the member's to format: {row}"
    );
    let series_by_key = json(
        get(
            &parts.app,
            "/admin/analytics/series?range=24h&group_by=key",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        group_in(&series_by_key, &earlier_key)["label"],
        "desktop (deleted)",
        "the series labels the earlier holder as the breakdown does"
    );
    let by_model = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=model",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        row_of(&by_model, "")["label"],
        "no model",
        "the model grouping's empty key reads no model: {by_model}"
    );
    let series_by_model = json(
        get(
            &parts.app,
            "/admin/analytics/series?range=24h&group_by=model",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        group_in(&series_by_model, "")["label"],
        "no model",
        "the series labels the empty key as the breakdown does"
    );
}

#[tokio::test]
async fn the_burn_files_an_agent_under_the_user_agent_group_its_pattern_names() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let agent = |id: &str, user_agent: &str| {
        let mut row = record(id, common::NOW - HOUR, "claude-sonnet-5-5", "s1");
        if let Record::Request { request, .. } = &mut row {
            request.user_agent = Some(user_agent.into());
        }
        row
    };
    parts
        .ledger
        .record(agent("agent-cli", "claude-cli/2.1.300 (external, cli)"));
    parts.ledger.record(agent("agent-curl", "curl/8.5.0"));
    for id in ["agent-cli", "agent-curl"] {
        common::landed(&parts, id).await;
    }
    let response = get(
        &parts.app,
        "/admin/analytics/burn?range=24h&group_by=user_agent&user_agent_groups=claude-cli%2F*",
        Some(&cookie),
    )
    .await;
    assert_eq!(
        response.status(),
        200,
        "the burn groups by the user agent as the page does"
    );
    let burn = json(response).await;
    let tokens: std::collections::BTreeMap<&str, u64> = burn["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["tokens"].as_u64().unwrap_or(0) > 0)
        .map(|p| (p["group"].as_str().unwrap(), p["tokens"].as_u64().unwrap()))
        .collect();
    assert_eq!(
        tokens,
        std::collections::BTreeMap::from([("claude-cli/*", 1_100), ("other", 1_100)]),
        "a pattern names its group and an agent no pattern matches files under other"
    );
    let too_many = (0..33)
        .map(|i| format!("p{i}"))
        .collect::<Vec<_>>()
        .join("%0A");
    let refused = get(
        &parts.app,
        &format!("/admin/analytics/burn?range=24h&user_agent_groups={too_many}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status(),
        400,
        "the patterns are held to the bound the breakdown holds them to"
    );
    assert_eq!(
        json(refused).await["error"],
        phoebis_ledger::PATTERNS_TOO_LONG
    );
}

#[tokio::test]
async fn the_burn_route_answers_only_the_twenty_busiest_sessions() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let session_request = |id: &str, session: &str, input: u64| Record::Request {
        request: RequestRecord {
            id: id.into(),
            received_at: now - 100,
            finished_at: Some(now - 50),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            session_id: Some(session.into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: id.into(),
            attempt: 1,
            account_id: "business".into(),
            account_kind: AccountKind::Oauth,
            started_at: now - 100,
            outcome: "succeeded".into(),
            input_tokens: Some(input),
            output_tokens: Some(10),
            ..Default::default()
        }],
        bodies: None,
    };
    // Twenty-one sessions with distinct token counts, written so all twenty-one land in the writer's one
    // batch; the smallest carries the fewest tokens and is the one the twenty-wide cut must drop.
    for i in 0..21u64 {
        let id = format!("r-cut-{i:02}");
        let session = format!("s-cut-{i:02}");
        parts.ledger.record(session_request(&id, &session, 100 + i));
    }
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("r-cut-20").await.unwrap()
    })
    .await;
    let burn = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=24h&group_by=session",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let points = burn["points"].as_array().unwrap();
    let groups: std::collections::BTreeSet<&str> = points
        .iter()
        .filter_map(|p| p["group"].as_str())
        .filter(|g| g.starts_with("s-cut-"))
        .collect();
    assert_eq!(
        groups.len(),
        20,
        "the twenty busiest sessions survive the cut: {groups:?}"
    );
    assert!(
        !groups.contains("s-cut-00"),
        "the session with the fewest tokens is the one the cut drops: {groups:?}"
    );
}

#[tokio::test]
async fn the_session_series_sizes_its_buckets_like_the_account_series_on_long_ranges() {
    let parts =
        common::admin_parts_full_costed(phoebis_ledger::test_tables::subscription_costs()).await;
    let cookie = login(&parts.app, "admin-secret").await;
    set_max_20x(&parts).await;
    let now = common::NOW;
    // A 7-day range buckets in 6 hours; `now` always falls in the trailing partial bucket the ceiling of the
    // hour leaves, since the newest bucket ends at `now`'s own hour rather than a 6-hour edge.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "r-trailing".into(),
            received_at: now,
            finished_at: Some(now + 500),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            session_id: Some("s-trailing".into()),
            model: "claude-sonnet-5-5".into(),
            canonical_model: "claude-sonnet-5-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "r-trailing".into(),
            attempt: 1,
            account_id: "business".into(),
            account_kind: AccountKind::Oauth,
            started_at: now,
            outcome: "succeeded".into(),
            input_tokens: Some(500),
            output_tokens: Some(50),
            ..Default::default()
        }],
        bodies: None,
    });
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("r-trailing").await.unwrap()
    })
    .await;
    let by_account = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=7d&group_by=account",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let by_session = json(
        get(
            &parts.app,
            "/admin/analytics/burn?range=7d&group_by=session",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let account_bucket_count = by_account["points"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["group"] == "business")
        .count();
    let session_points = by_session["points"].as_array().unwrap();
    let session_bucket_count = session_points
        .iter()
        .filter(|p| p["group"] == "s-trailing")
        .count();
    assert_eq!(
        session_bucket_count, account_bucket_count,
        "the session series answers as many points over the range as the account series does"
    );
    let trailing = session_points
        .iter()
        .rfind(|p| p["group"] == "s-trailing")
        .unwrap();
    assert_eq!(
        trailing["uncached_tokens"].as_u64(),
        Some(500),
        "the trailing partial bucket still carries the attempt inside it: {trailing}"
    );
    let account_trailing = by_account["points"]
        .as_array()
        .unwrap()
        .iter()
        .rfind(|p| p["group"] == "business")
        .unwrap();
    // 500 input and 50 output tokens of Sonnet 5.5 at the test weight 2 are 2 * (500 + 50 * 10) = 2,000 units, 2 of
    // Ultra's 1,000 on the week.
    let seven_day = 2.0;
    assert!(
        account_trailing["five_hour_share"].as_f64().unwrap_or(0.0) > 0.0
            && (account_trailing["seven_day_share"].as_f64().unwrap() - seven_day).abs() < 1e-9,
        "the account series prices the same attempt's share of both windows in its trailing bucket: \
         {account_trailing} against {seven_day}"
    );
}

#[tokio::test]
async fn the_rewrites_route_answers_the_series_and_the_moves_by_reason_and_by_fit() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let hour_ago = now - HOUR;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "r-rewrite".into(),
            received_at: hour_ago,
            finished_at: Some(hour_ago + 500),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            session_id: Some("s1".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            held: Some(
                r#"{"waited_on":["business","business"],"cohort":null,"held_ms":2500,"waits":[{"reason":"cap","held_ms":500},{"reason":"slow_down","held_ms":2000}]}"#
                    .into(),
            ),
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "r-rewrite".into(),
            attempt: 1,
            account_id: "business".into(),
            account_kind: AccountKind::Oauth,
            started_at: hour_ago,
            outcome: "succeeded".into(),
            cache_write_5m_tokens: Some(500),
            selection: Some(
                r#"{"strategy":"pace","tier":null,"renewed":false,"moved":"shed","skipped":[]}"#
                    .into(),
            ),
            ..Default::default()
        }],
        bodies: None,
    });
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 100,
        kind: "pin_migrated".into(),
        account_id: Some("business".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s1".into()),
        model: Some("claude-sonnet-5".into()),
        actor: None,
        detail: Some(
            serde_json::json!({ "from_account": "direct", "epoch": 2, "reason": "shed", "fit": "least_bad" })
                .to_string(),
        ),
        pool_id: None,
        agent_id: None,
        request_id: None,
        from_account_id: Some("direct".into()),
    }));
    parts.ledger.record(Record::Event(EventRecord {
        at: hour_ago + 200,
        kind: "pin_migrated".into(),
        account_id: Some("direct".into()),
        key_id: Some("desktop".into()),
        session_id: Some("s2".into()),
        model: Some("claude-sonnet-5".into()),
        actor: None,
        detail: Some(
            serde_json::json!({ "from_account": "business", "epoch": 1, "reason": "spent", "fit": "fits" })
                .to_string(),
        ),
        pool_id: None,
        agent_id: None,
        request_id: None,
        from_account_id: Some("business".into()),
    }));
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("r-rewrite").await.unwrap()
    })
    .await;
    // The two moves land in the writer's batches after the request, so the read waits for both.
    let rewrites = wait_json(
        &parts.app,
        "/admin/analytics/rewrites?range=24h",
        &cookie,
        |v| v["moves"]["spent"] == 1,
    )
    .await;
    let total: u64 = rewrites["points"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["rewrite_tokens"].as_u64().unwrap())
        .sum();
    assert_eq!(total, 500, "the moved attempt's cache write is the rewrite");
    assert_eq!(
        rewrites["moves"],
        serde_json::json!({ "shed": 1, "spent": 1 }),
        "the moves by reason, each the sum over its fits"
    );
    assert_eq!(
        rewrites["moves_by_reason_and_fit"],
        serde_json::json!({ "shed": { "least_bad": 1 }, "spent": { "fits": 1 } }),
        "each reason keeps its destinations' own fits"
    );
    let points = rewrites["points"].as_array().unwrap();
    let held = rewrites["held"]
        .as_array()
        .expect("the held time per bucket");
    assert_eq!(
        held.iter().map(|p| &p["at"]).collect::<Vec<_>>(),
        points.iter().map(|p| &p["at"]).collect::<Vec<_>>(),
        "one held point per bucket, at the rewrite points' edges"
    );
    let waited: Vec<&serde_json::Value> = held.iter().filter(|p| p["requests"] != 0).collect();
    assert_eq!(
        waited
            .iter()
            .map(|p| (p["held_ms"].as_u64(), p["requests"].as_u64()))
            .collect::<Vec<_>>(),
        [(Some(2_000), Some(1))],
        "the request's slow-down wait alone, in its bucket: {held:?}"
    );
}

/// The rewrites route reads the accounts and the pools its query names: the moves and the rewrite tokens keep the named
/// account's rows, and the held time the named pool's.
#[tokio::test]
async fn the_rewrites_route_reads_the_named_accounts_and_pools_alone() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let hour_ago = common::NOW - HOUR;
    // A moved request's cache write and a slow-down wait, on `account` in `pool`.
    let moved = |id: &str, account: &str, pool: &str, written: u64, held_ms: u64| Record::Request {
        request: RequestRecord {
            id: id.into(),
            received_at: hour_ago,
            finished_at: Some(hour_ago + 500),
            key_id: Some("desktop".into()),
            pool_id: Some(pool.into()),
            session_id: Some(id.into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            held: Some(format!(
                r#"{{"waited_on":["{account}"],"cohort":null,"held_ms":{held_ms},"waits":[{{"reason":"slow_down","held_ms":{held_ms}}}]}}"#
            )),
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: id.into(),
            attempt: 1,
            account_id: account.into(),
            account_kind: AccountKind::Oauth,
            started_at: hour_ago,
            outcome: "succeeded".into(),
            cache_write_5m_tokens: Some(written),
            selection: Some(
                r#"{"strategy":"pace","tier":null,"renewed":false,"moved":"shed","skipped":[]}"#
                    .into(),
            ),
            ..Default::default()
        }],
        bodies: None,
    };
    let migrated = |at: i64, account: &str, from: &str, reason: &str| {
        Record::Event(EventRecord {
            at,
            kind: "pin_migrated".into(),
            account_id: Some(account.into()),
            key_id: Some("desktop".into()),
            session_id: Some("s1".into()),
            model: Some("claude-sonnet-5".into()),
            actor: None,
            detail: Some(
                serde_json::json!({ "from_account": from, "epoch": 1, "reason": reason, "fit": "fits" })
                    .to_string(),
            ),
            pool_id: None,
            agent_id: None,
            request_id: None,
            from_account_id: Some(from.into()),
        })
    };
    parts
        .ledger
        .record(moved("r-business", "business", "main", 500, 2_000));
    parts
        .ledger
        .record(moved("r-direct", "direct", "side", 300, 700));
    parts
        .ledger
        .record(migrated(hour_ago + 100, "business", "direct", "shed"));
    parts
        .ledger
        .record(migrated(hour_ago + 200, "direct", "business", "spent"));
    let every = wait_json(
        &parts.app,
        "/admin/analytics/rewrites?range=24h",
        &cookie,
        |v| v["moves"]["shed"] == 1 && v["moves"]["spent"] == 1,
    )
    .await;
    let rewrite_tokens = |v: &serde_json::Value| -> u64 {
        v["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["rewrite_tokens"].as_u64().unwrap())
            .sum()
    };
    let waits = |v: &serde_json::Value| -> Vec<(u64, u64)> {
        v["held"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|p| p["requests"] != 0)
            .map(|p| {
                (
                    p["held_ms"].as_u64().unwrap(),
                    p["requests"].as_u64().unwrap(),
                )
            })
            .collect()
    };
    assert_eq!(
        (rewrite_tokens(&every), waits(&every)),
        (800, vec![(2_700, 2)]),
        "the unfiltered read holds both accounts' writes and both pools' waits: {every}"
    );
    let by_account = json(
        get(
            &parts.app,
            "/admin/analytics/rewrites?range=24h&accounts=business",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (rewrite_tokens(&by_account), &by_account["moves"]),
        (500, &serde_json::json!({ "shed": 1 })),
        "the business account's write and move alone: {by_account}"
    );
    let by_pool = json(
        get(
            &parts.app,
            "/admin/analytics/rewrites?range=24h&pools=main",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        waits(&by_pool),
        [(2_000, 1)],
        "the main pool's wait alone: {by_pool}"
    );
}

#[tokio::test]
async fn a_pool_row_answers_moves_per_hour_by_reason() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(
        &parts.app,
        "/admin/accounts",
        r#"{"id":"outside","kind":"oauth","label":"Outside"}"#,
        Some(&cookie),
    )
    .await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0},{"account_id":"direct","priority":1}]}"#, Some(&cookie)).await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"other","label":"Other","strategy":"priority","members":[{"account_id":"outside","priority":0}]}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"empty","label":"Empty","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let now = common::NOW;
    let event_at = |account: &str, reason: &str, at: i64| {
        Record::Event(EventRecord {
            at,
            kind: "pin_migrated".into(),
            account_id: Some(account.into()),
            key_id: Some("desktop".into()),
            session_id: Some("s1".into()),
            model: Some("claude-sonnet-5".into()),
            actor: None,
            detail: Some(serde_json::json!({ "reason": reason }).to_string()),
            pool_id: None,
            agent_id: None,
            request_id: None,
            from_account_id: None,
        })
    };
    let event = |account: &str, reason: &str| event_at(account, reason, now - 100);
    parts.ledger.record(event("business", "shed"));
    parts.ledger.record(event("direct", "shed"));
    parts.ledger.record(event("business", "spent"));
    // A shed of another pool's account, left out of "main"'s count.
    parts.ledger.record(event("outside", "shed"));
    // 61 minutes ago: outside the last hour, so this one is not counted either.
    parts
        .ledger
        .record(event_at("business", "shed", now - 61 * 60_000));
    let pools = wait_json(&parts.app, "/admin/pools", &cookie, |v| {
        v["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "main")
            .is_some_and(|p| p["moves_per_hour"]["shed"] == 2.0)
    })
    .await;
    let pool = |id: &str| {
        pools["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(
        (
            pool("main")["moves_per_hour"]["shed"].as_f64(),
            pool("main")["moves_per_hour"]["spent"].as_f64()
        ),
        (Some(2.0), Some(1.0)),
        "the hour-old move and another pool's account are both left out"
    );
    assert_eq!(
        pool("empty")["moves_per_hour"],
        serde_json::json!({}),
        "a memberless pool answers an empty map"
    );
}

#[tokio::test]
async fn a_polled_route_holds_the_reader_once_per_poll() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    // Two pools with a member each, so the pools route has per-pool work to fold.
    let pool = |id: &str, label: &str, member: &str| {
        format!(
            r#"{{"id":"{id}","label":"{label}","strategy":"priority","members":[{{"account_id":"{member}","priority":0}}]}}"#
        )
    };
    let main = post(
        &parts.app,
        "/admin/pools",
        &pool("main", "Main", "direct"),
        Some(&cookie),
    )
    .await;
    assert_eq!(main.status(), 201, "the pool main is created");
    let second = post(
        &parts.app,
        "/admin/pools",
        &pool("second", "Second", "business"),
        Some(&cookie),
    )
    .await;
    assert_eq!(second.status(), 201, "the pool second is created");
    let mut reads = Vec::new();
    for path in [
        "/admin/pools",
        "/admin/sessions",
        "/admin/dashboard",
        "/admin/analytics/accounts?range=24h",
    ] {
        let before = parts.db.debug_page_reads();
        let response = get(&parts.app, path, Some(&cookie)).await;
        assert_eq!(response.status(), 200, "{path}");
        reads.push((path, parts.db.debug_page_reads() - before));
    }
    assert_eq!(
        reads,
        [
            ("/admin/pools", 1),
            ("/admin/sessions", 1),
            ("/admin/dashboard", 1),
            ("/admin/analytics/accounts?range=24h", 1)
        ],
        "each route holds the reader once per poll"
    );
}

#[tokio::test]
async fn a_request_answers_its_class_and_each_attempts_trace_with_skipped_as_named_objects_on_the_wire(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "r-trace".into(),
            received_at: common::NOW,
            finished_at: Some(common::NOW + 500),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            session_id: Some("s1".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            request_class: Some("main".into()),
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "r-trace".into(),
            attempt: 1,
            account_id: "business".into(),
            account_kind: AccountKind::Oauth,
            started_at: common::NOW,
            outcome: "succeeded".into(),
            selection: Some(
                r#"{"strategy":"pace","tier":null,"renewed":false,"moved":null,"skipped":[{"account_id":"direct","obstacle":"cooldown"}]}"#
                    .into(),
            ),
            ..Default::default()
        }],
        bodies: None,
    });
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("r-trace").await.unwrap()
    })
    .await;
    let raw = get(&parts.app, "/admin/requests/r-trace", Some(&cookie)).await;
    let body = json(raw).await;
    assert_eq!(body["request"]["request_class"], "main");
    let skipped = &body["request"]["attempts"][0]["selection"]["skipped"];
    assert!(skipped.is_array());
    assert_eq!(
        skipped[0],
        serde_json::json!({ "account_id": "direct", "obstacle": "cooldown" }),
        "a named object on the wire, never a tuple: {body}"
    );
}

/// The view's bar sends an emptied field as an empty value, which the route reads as absent, so the list narrows
/// nothing where the ledger, which applies a filter as given, would keep only a request stored under the empty value.
#[tokio::test]
async fn an_empty_filter_field_on_the_request_log_lists_every_request() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    for (id, agent_id, age) in [("e-main", Some("main"), 1), ("e-none", None, 2)] {
        let mut row = record(id, common::NOW - age * 1_000, "claude-sonnet-5", "s1");
        if let Record::Request { request, .. } = &mut row {
            request.agent_id = agent_id.map(String::from);
        }
        parts.ledger.record(row);
    }
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("e-none").await.unwrap()
    })
    .await;
    for field in ["agent_id", "client", "request", "session", "user_agent"] {
        let uri = format!("/admin/requests?{field}=");
        let body = json(get(&parts.app, &uri, Some(&cookie)).await).await;
        let ids: Vec<&str> = body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(
            ids,
            ["e-main", "e-none"],
            "an empty {field} lists every request: {body}"
        );
    }
}

#[tokio::test]
async fn the_request_log_answers_the_diagnostics_source_and_narrows_by_reason_effort_and_class() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    // Each row's thinking source differs from its cache source, so an answer read off the other column shows.
    let planted = [
        (
            "d-client",
            Some("client"),
            Some("router"),
            Some("high"),
            Some("main"),
            "none",
            Some("thinking.organization_binding_mismatch"),
        ),
        (
            "d-router",
            Some("router"),
            None,
            None,
            None,
            "messages_changed",
            None,
        ),
        (
            "d-none",
            None,
            Some("client"),
            Some("ultra"),
            Some("bad class"),
            "none",
            None,
        ),
    ];
    for ((id, source, thinking, effort, class, reason, dropped), age) in
        planted.into_iter().zip(1..)
    {
        let mut row = record(id, common::NOW - age * 1_000, "claude-sonnet-5", "s1");
        if let Record::Request {
            request, attempts, ..
        } = &mut row
        {
            request.diagnostics_source = source.map(String::from);
            request.thinking_diagnostics_source = thinking.map(String::from);
            request.effort = effort.map(String::from);
            request.request_class = class.map(String::from);
            attempts[0].cache_miss_reason = Some(reason.into());
            attempts[0].input_transformations = dropped.map(|key| {
                serde_json::from_value(
                    serde_json::json!({ key: { "blocks": 1, "first_message": 0 } }),
                )
                .unwrap()
            });
        }
        parts.ledger.record(row);
    }
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("d-none").await.unwrap()
    })
    .await;
    let words = [
        (
            "d-client",
            serde_json::json!("client"),
            serde_json::json!("router"),
        ),
        (
            "d-router",
            serde_json::json!("router"),
            serde_json::Value::Null,
        ),
        (
            "d-none",
            serde_json::Value::Null,
            serde_json::json!("client"),
        ),
    ];
    let listed = json(get(&parts.app, "/admin/requests", Some(&cookie)).await).await;
    let rows = listed["requests"].as_array().unwrap();
    assert_eq!(rows.len(), words.len(), "{listed}");
    for (row, (id, word, thinking)) in rows.iter().zip(&words) {
        assert_eq!(
            (
                row["id"].as_str(),
                row.get("diagnostics_source"),
                row.get("thinking_diagnostics_source")
            ),
            (Some(*id), Some(word), Some(thinking)),
            "the list answers each row's two sources"
        );
        let shown =
            json(get(&parts.app, &format!("/admin/requests/{id}"), Some(&cookie)).await).await;
        assert_eq!(
            (
                shown["request"].get("diagnostics_source"),
                shown["request"].get("thinking_diagnostics_source")
            ),
            (Some(word), Some(thinking)),
            "the detail answers {id}'s sources as the list does"
        );
    }
    for (query, expected) in [
        ("cache_miss_reasons=messages_changed", &["d-router"][..]),
        ("efforts=none,other", &["d-router", "d-none"]),
        ("request_classes=-", &["d-router"]),
        ("request_classes=other", &["d-none"]),
        (
            "input_transformations=thinking.organization_binding_mismatch",
            &["d-client"],
        ),
    ] {
        let body = json(
            get(
                &parts.app,
                &format!("/admin/requests?{query}"),
                Some(&cookie),
            )
            .await,
        )
        .await;
        let ids: Vec<&str> = body["requests"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert_eq!(ids, expected, "{query}");
    }
}

#[tokio::test]
async fn the_request_log_answers_null_token_counts_where_the_serving_attempt_stored_none_or_no_attempt_served(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .ledger
        .record(answered("u-stored", common::NOW - 1_000, &[(200, Some(0))]));
    parts
        .ledger
        .record(answered("u-unstored", common::NOW - 2_000, &[(200, None)]));
    let mut refused = answered("u-refused", common::NOW - 3_000, &[]);
    if let Record::Request { request, .. } = &mut refused {
        request.status = Some(403);
        request.outcome = "rejected".into();
    }
    parts.ledger.record(refused);
    fake_upstream::wait_for_async(Duration::from_secs(5), || async {
        parts.db.request("u-refused").await.unwrap()
    })
    .await;
    let listed = json(get(&parts.app, "/admin/requests", Some(&cookie)).await).await;
    let counts: Vec<_> = listed["requests"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].as_str(),
                r["usage"].get("input").cloned(),
                r["usage"].get("output").cloned(),
            )
        })
        .collect();
    let null = Some(serde_json::Value::Null);
    assert_eq!(
        counts,
        [
            (
                Some("u-stored"),
                Some(serde_json::json!(2_000)),
                Some(serde_json::json!(100))
            ),
            (Some("u-unstored"), null.clone(), null.clone()),
            (Some("u-refused"), null.clone(), null),
        ],
        "a stored count reads as stored, and a count no attempt stored reads null: {listed}"
    );
}

#[tokio::test]
async fn budgets_route_answers_a_members_spend_against_its_budget() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    // "metered" carries a budget in "aux" (proving its row sorts by pool ahead of "main") while "business" rides
    // "main" unbudgeted (proving the route excludes it).
    parts
        .store
        .insert_account(&phoebis_store::AccountRow {
            label: "Metered".into(),
            ..phoebis_store::AccountRow::for_tests("metered", phoebis_store::AccountKind::ApiKey)
        })
        .unwrap();
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority",
        "members":[{"account_id":"business","priority":0},
                   {"account_id":"direct","priority":1,"budget_daily_usd":20.0,"budget_monthly_usd":50.0}]}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"aux","label":"Aux","strategy":"priority",
        "members":[{"account_id":"metered","priority":0,"budget_daily_usd":5.0}]}"#,
        Some(&cookie),
    )
    .await;
    // A real priced attempt, so the writer's own refresh reports a real spend; the route's job is reading it
    // back, not computing it.
    let mut spend = record("r1", common::NOW, "claude-sonnet-5", "s1");
    if let Record::Request { attempts, .. } = &mut spend {
        attempts[0].account_id = "direct".into();
        attempts[0].account_kind = AccountKind::ApiKey;
    }
    parts.ledger.record(spend);
    let budgets = wait_json(&parts.app, "/admin/analytics/budgets", &cookie, |v| {
        v["members"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["spent_usd"].as_f64().is_some_and(|s| s > 0.0))
    })
    .await;
    let members = budgets["members"].as_array().unwrap();
    assert_eq!(
        members.len(),
        3,
        "business's unbudgeted membership in main is excluded; one row answers per budgeted period: {budgets}"
    );
    assert_eq!(
        (
            members[0]["pool_id"].as_str(),
            members[0]["account_id"].as_str(),
            members[0]["budget_usd"].as_f64(),
            members[0]["budget_period"].as_str(),
            members[0]["kind"].as_str(),
        ),
        (
            Some("aux"),
            Some("metered"),
            Some(5.0),
            Some("day"),
            Some("api_key")
        ),
        "sorted by pool id ahead of main"
    );
    assert_eq!(
        (
            members[1]["pool_id"].as_str(),
            members[1]["account_id"].as_str(),
            members[1]["budget_usd"].as_f64(),
            members[1]["budget_period"].as_str(),
            members[1]["kind"].as_str(),
        ),
        (
            Some("main"),
            Some("direct"),
            Some(20.0),
            Some("day"),
            Some("api_key")
        ),
        "a member with both budgets answers its day ahead of its month"
    );
    let member = &members[2];
    assert_eq!(
        (
            member["pool_id"].as_str(),
            member["account_id"].as_str(),
            member["budget_usd"].as_f64(),
            member["budget_period"].as_str(),
            member["kind"].as_str(),
        ),
        (
            Some("main"),
            Some("direct"),
            Some(50.0),
            Some("month"),
            Some("api_key")
        ),
        "a budgeted period names its pool, account, and budget"
    );
    assert_eq!(
        member["period_end"].as_i64(),
        Some(common::month_end()),
        "the period end is the calendar month's own boundary at the fixture's clock"
    );
}

#[tokio::test]
async fn budgets_route_refuses_once_the_router_is_gone() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts.router.shutdown().await.unwrap();
    let refused = get(&parts.app, "/admin/analytics/budgets", Some(&cookie)).await;
    assert_eq!(refused.status(), 503);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("the router is not available")
    );
}

#[tokio::test]
async fn placements_route_answers_the_seeded_ledgers_rows_by_rung() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"other","label":"Other","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let generation_of = |key: &str| common::generation(&parts.store, key);
    let plant = |id: &str,
                 key: &str,
                 at: i64,
                 rung: &str,
                 prefix_tokens: u64,
                 cache_read_tokens: u64| {
        Record::Request {
            request: RequestRecord {
                id: id.into(),
                received_at: at,
                finished_at: Some(at + 500),
                key_id: Some(key.into()),
                key_generation: generation_of(key),
                pool_id: Some("main".into()),
                canonical_model: "claude-sonnet-5".into(),
                model: "claude-sonnet-5".into(),
                kind: "inference".into(),
                origin: "client".into(),
                outcome: "succeeded".into(),
                attempts: 1,
                ..Default::default()
            },
            attempts: vec![AttemptRecord {
                request_id: id.into(),
                attempt: 1,
                account_id: "business".into(),
                account_kind: AccountKind::Oauth,
                outcome: "succeeded".into(),
                cache_read_tokens: Some(cache_read_tokens),
                selection: Some(format!(
                    r#"{{"placement":{{"rung":"{rung}","depth":1,"prefix_tokens":{prefix_tokens}}}}}"#
                )),
                ..Default::default()
            }],
            bodies: None,
        }
    };
    // A hit and a miss on the same rung, so the ratio the route answers is not a coincidence of the seed:
    // inverting or fixing `hit_share` at either extreme would still pass a seed of one hit alone.
    parts.ledger.record(plant(
        "p-content",
        "desktop",
        common::NOW - 5_000,
        "content",
        500,
        500,
    ));
    parts.ledger.record(plant(
        "p-content-miss",
        "desktop",
        common::NOW - 4_500,
        "content",
        500,
        200,
    ));
    parts.ledger.record(plant(
        "p-static",
        "desktop",
        common::NOW - 4_000,
        "static",
        200,
        50,
    ));
    // Under a different key, so the `keys` filter has something of its own to exclude.
    parts.ledger.record(plant(
        "p-other-key",
        "other",
        common::NOW - 3_000,
        "with_main",
        0,
        10,
    ));
    for id in ["p-content", "p-content-miss", "p-static", "p-other-key"] {
        fake_upstream::wait_for_async(Duration::from_secs(5), || async {
            parts.db.request(id).await.unwrap()
        })
        .await;
    }
    let placed = json(
        get(
            &parts.app,
            "/admin/analytics/placements?range=24h",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let row = |placed: &serde_json::Value, rung: &str| {
        placed["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["rung"] == rung)
            .cloned()
    };
    assert_eq!(
        (
            row(&placed, "content").as_ref().unwrap()["placements"].as_u64(),
            row(&placed, "content").as_ref().unwrap()["hits"].as_u64(),
            row(&placed, "content").as_ref().unwrap()["hit_share"].as_f64(),
            row(&placed, "content").as_ref().unwrap()["cache_read_tokens"].as_u64(),
            row(&placed, "content").as_ref().unwrap()["promised_tokens"].as_u64(),
        ),
        (Some(2), Some(1), Some(0.5), Some(700), Some(1_000)),
        "one hit among two placements reads the true ratio, not the extremes a single-row seed cannot tell apart"
    );
    assert_eq!(
        (
            row(&placed, "static").as_ref().unwrap()["placements"].as_u64(),
            row(&placed, "static").as_ref().unwrap()["hits"].as_u64(),
            row(&placed, "static").as_ref().unwrap()["hit_share"].as_f64(),
        ),
        (Some(1), Some(1), Some(1.0)),
        "a static placement is a hit on any read at all"
    );
    assert!(
        row(&placed, "with_main").is_some(),
        "the other key's placement is answered without a keys filter"
    );
    let filtered = json(
        get(
            &parts.app,
            "/admin/analytics/placements?range=24h&keys=desktop",
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert!(
        row(&filtered, "with_main").is_none(),
        "a keys filter naming desktop excludes the other key's placement"
    );
    assert_eq!(
        row(&filtered, "content").as_ref().unwrap()["placements"].as_u64(),
        Some(2),
        "desktop's own rows still answer under the filter"
    );
}

/// One probe the harness's relay refused at admission with its own `503 ledger_behind`, sent by the harness's
/// keepalive engine: the pool `main` warming `direct`, the key `desktop`, and one client request that arms the recipe
/// while the reading is clear, the probe going out once the reading is behind. Answers when the ledger holds the
/// probe's row.
async fn one_held_probe() -> (common::Full, String) {
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tower::ServiceExt;
    let behind = std::sync::Arc::new(AtomicBool::new(false));
    let reading = behind.clone();
    let parts = common::admin_parts_full_with_accounting(std::sync::Arc::new(move |_| {
        phoebis_relay::Accounting {
            behind: reading.load(Ordering::SeqCst),
        }
    }))
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}],"keepalive":{"enabled":true}}"#, Some(&cookie)).await;
    parts.router.reload().await.unwrap();
    let secret = common::created_key_secret(
        &parts.app,
        &cookie,
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
    )
    .await;
    common::report_as_the_mod(
        &parts.keepalive,
        &secret,
        serde_json::json!({
            "protocol": 1,
            "event": "session_start",
            "session_id": "s1",
            "instance_id": "i1",
            "sequence": 1
        }),
    )
    .await;
    phoebis_session_engine::spawn_observer(parts.keepalive.clone());
    parts.up.add_credential_rule(
        common::API_KEY,
        "/v1/messages",
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"id":"m","type":"message","content":[],"usage":{"input_tokens":10,"cache_creation_input_tokens":2000,"cache_creation":{"ephemeral_5m_input_tokens":2000,"ephemeral_1h_input_tokens":0},"output_tokens":10}}"#.to_vec(),
        },
    );
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", &secret)
        .header("content-type", "application/json")
        .header("user-agent", "claude-cli/2.1.269 (external, sdk-cli)")
        .header("x-claude-code-session-id", "s1")
        .header("x-claude-code-agent-id", "main")
        .header("x-claude-code-request-class", "main")
        .body(axum::body::Body::from(
            r#"{"model":"claude-sonnet-4-5","max_tokens":1,"messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#,
        ))
        .unwrap();
    let resp = phoebis_relay::router(parts.relay.clone())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.into_body().collect().await.unwrap();
    let main = || {
        parts
            .keepalive
            .recipes()
            .into_iter()
            .find(|line| line.session_id == "s1" && line.agent_id == "main")
    };
    let due = wait_for(Duration::from_secs(5), || {
        main().and_then(|line| line.next_probe_at)
    })
    .await;
    behind.store(true, Ordering::SeqCst);
    parts.clock_cell.store(due + 1_000, Ordering::SeqCst);
    parts.keepalive.step().await;
    // The dispatch words the cause `probing`, and the probe's result replaces it.
    let line = wait_for(Duration::from_secs(5), || {
        main().filter(|line| line.cause != phoebis_session_engine::Reason::Probing)
    })
    .await;
    assert_eq!(
        (line.probes_today, line.cause),
        (1, phoebis_session_engine::Reason::LedgerBehind),
        "the relay's admission refused the one probe"
    );
    wait_for(Duration::from_secs(5), || {
        parts
            .db
            .read_blocking(|c| {
                phoebis_ledger::read_rollups(
                    c,
                    0,
                    i64::MAX,
                    &phoebis_ledger::RollupSelect::default(),
                )
            })
            .unwrap()
            .iter()
            .any(|r| r.kind == "probe")
            .then_some(())
    })
    .await;
    (parts, cookie)
}

/// The router's own `503 ledger_behind` is no answer from the account, so the overview's day counts the probe under
/// `held` and leaves it out of `failed`.
#[tokio::test]
async fn the_overview_counts_a_probe_the_router_held_under_held_and_not_as_failed() {
    let (parts, cookie) = one_held_probe().await;
    let overview = json(get(&parts.app, "/admin/keepalive/overview", Some(&cookie)).await).await;
    let probes = &overview["probes_24h"];
    assert_eq!(
        (
            probes["held"].as_u64(),
            probes["failed"].as_u64(),
            probes["ok"].as_u64(),
            probes["skipped"].as_u64()
        ),
        (Some(1), Some(0), Some(0), Some(0)),
        "{overview}"
    );
}

/// The analytics groups count the same held probe under `probes.held`, and with probes counted as requests its row
/// counts under no request, no failure and no rejection, on the breakdown and on the series alike.
#[tokio::test]
async fn an_analytics_group_counts_a_probe_the_router_held_under_held_and_not_as_failed_or_rejected(
) {
    let (parts, cookie) = one_held_probe().await;
    let breakdown = json(
        get(
            &parts.app,
            "/admin/analytics/breakdown?range=24h&group_by=key&include_probes=true",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let row = breakdown["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == "desktop")
        .unwrap_or_else(|| panic!("no desktop group: {breakdown}"));
    let counts = |g: &serde_json::Value| {
        (
            g["probes"]["held"].as_u64(),
            g["probes"]["failed"].as_u64(),
            g["requests"].as_u64(),
            g["succeeded"].as_u64(),
            g["failed"].as_u64(),
            g["rejected"].as_u64(),
        )
    };
    assert_eq!(
        counts(row),
        (Some(1), Some(0), Some(1), Some(1), Some(0), Some(0)),
        "the client request alone, the held probe outside the requests: {row}"
    );
    let series = json(
        get(
            &parts.app,
            "/admin/analytics/series?range=24h&group_by=key&include_probes=true",
            Some(&cookie),
        )
        .await,
    )
    .await;
    let groups: Vec<&serde_json::Value> = series["points"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|p| p["groups"].as_array().unwrap())
        .filter(|g| g["key"] == "desktop")
        .collect();
    assert_eq!(groups.len(), 1, "one bucket holds both rows: {series}");
    assert_eq!(
        counts(groups[0]),
        (Some(1), Some(0), Some(1), Some(1), Some(0), Some(0)),
        "{series}"
    );
}

/// A pool of the one API-key member and the key that reaches it, so a selection through the harness's router places
/// on `direct` without a pairing.
async fn routed(parts: &common::Full, cookie: &str) {
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#,
        Some(cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(cookie),
    )
    .await;
}

/// One selection through the harness's router as the relay asks for it, at `at`, under a session of the request's
/// own.
async fn decide(parts: &common::Full, request_id: &str, seq: u32, attempt: u32, at: i64) {
    let answer = parts
        .router
        .select(select_request(parts, request_id, seq, attempt, at))
        .await
        .unwrap();
    assert!(
        matches!(answer.result, phoebis_routing::SelectResult::Selected(_)),
        "the pool's member answers a selection"
    );
}

/// The selection `decide` asks the harness's router for.
fn select_request(
    parts: &common::Full,
    request_id: &str,
    seq: u32,
    attempt: u32,
    at: i64,
) -> phoebis_routing::SelectRequest {
    let snapshot = parts.router.snapshot();
    let key = snapshot
        .key("desktop")
        .expect("the key is in the snapshot")
        .clone();
    let candidates =
        phoebis_routing::resolve(&snapshot, &key, "claude-sonnet-5", "claude-sonnet-5")
            .expect("the pool allows the model");
    phoebis_routing::SelectRequest {
        request_id: request_id.into(),
        attempt,
        seq,
        key_id: "desktop".into(),
        key_generation: common::generation(&parts.store, "desktop"),
        agent_id: "main".into(),
        session_id: format!("s-{request_id}"),
        canonical_model: "claude-sonnet-5".into(),
        folded_model: "claude-sonnet-5".into(),
        candidates,
        portability: phoebis_routing::Portability::Portable,
        bind_cause: None,
        credit_account: None,
        attempted: Vec::new(),
        now: at,
        received_at: at,
        fallback_ms: 60_000,
        revision: snapshot.revision,
        probe: None,
        count: false,
        request_class: None,
        context_compacted: false,
        boundaries: std::sync::Arc::from([]),
        client: phoebis_routing::ClientClass::ClaudeCode,
        entrypoint: None,
        static_boundaries: std::sync::Arc::from([]),
        marker: false,
        parent_agent_id: None,
        failed_over: None,
        pin_ended: false,
        keepalive_stopped: false,
        holds: Vec::new(),
        dialed: false,
        held_out: false,
        lane: phoebis_routing::lane_key("claude-sonnet-5", "standard", "none", "-"),
        fast: false,
        classifier: false,
        body_tokens: 0,
        effort: None,
    }
}

fn routing_event(at: i64, kind: &str) -> Record {
    Record::Event(EventRecord {
        at,
        kind: kind.into(),
        account_id: Some("direct".into()),
        detail: Some(r#"{"scope":"account"}"#.into()),
        ..Default::default()
    })
}

/// A request whose attempts answered on `direct`: each `(status, cache read)`, usage only where a read is named.
fn answered(id: &str, at: i64, attempts: &[(u16, Option<u64>)]) -> Record {
    Record::Request {
        request: RequestRecord {
            id: id.into(),
            received_at: at,
            finished_at: Some(at + 5_000),
            key_id: Some("desktop".into()),
            pool_id: Some("main".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: attempts.last().map(|(status, _)| *status),
            outcome: "succeeded".into(),
            attempts: attempts.len() as u32,
            ..Default::default()
        },
        attempts: attempts
            .iter()
            .zip(1..)
            .map(|((status, read), n)| AttemptRecord {
                request_id: id.into(),
                attempt: n,
                account_id: "direct".into(),
                account_kind: AccountKind::ApiKey,
                started_at: at,
                finished_at: Some(at + i64::from(n) * 1_000),
                upstream_status: Some(*status),
                outcome: if *status == 200 {
                    "succeeded"
                } else {
                    "rate_limited"
                }
                .into(),
                input_tokens: read.map(|_| 2_000),
                output_tokens: read.map(|_| 100),
                cache_read_tokens: *read,
                ..Default::default()
            })
            .collect(),
        bodies: None,
    }
}

const DECISION_ROW_KEYS: &[&str] = &[
    "type",
    "request_id",
    "seq",
    "attempt",
    "attempt_count",
    "at",
    "kind",
    "probe",
    "key_id",
    "pool_id",
    "session_id",
    "agent_id",
    "model",
    "account_id",
    "from_account_id",
    "by",
    "fact",
    "rule",
    "strategy",
    "tier",
    "rung",
    "score",
    "runner_up",
    "skipped",
    "warmth",
    "hold",
    "exhaustion",
    "refusal",
    "fast",
    "cache",
    "status",
];

const EVENT_ROW_KEYS: &[&str] = &[
    "type",
    "id",
    "at",
    "kind",
    "account_id",
    "key_id",
    "pool_id",
    "session_id",
    "agent_id",
    "model",
    "request_id",
    "actor",
    "detail",
];

fn keys_of(row: &serde_json::Value) -> Vec<&str> {
    row.as_object()
        .expect("a row is an object")
        .keys()
        .map(String::as_str)
        .collect()
}

#[tokio::test]
async fn the_routing_log_answers_the_merged_page_with_the_api_page_s_field_names() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    routed(&parts, &cookie).await;
    let now = common::NOW;
    decide(&parts, "r1", 1, 1, now + 1_000).await;
    decide(&parts, "r2", 1, 1, now + 3_000).await;
    parts
        .ledger
        .record(routing_event(now + 2_000, "cooldown_set"));
    parts
        .ledger
        .record(routing_event(now + 3_000, "cooldown_cleared"));
    // `from` as an RFC 3339 instant, `to` as Unix milliseconds: the route reads both. The page opens a millisecond
    // past `now`, the instant the store stamped the pool and the key with, so their registry rows stay off it.
    let page = wait_json(
        &parts.app,
        &format!(
            "/admin/routing-log?from=2026-10-11T12:16:40.001Z&to={}",
            now + 10_000
        ),
        &cookie,
        |v| v["rows"].as_array().is_some_and(|rows| rows.len() == 6),
    )
    .await;
    let rows = page["rows"].as_array().unwrap();
    // Each placement pins its session, so a `pin_created` event lands at the instant of its decision.
    assert_eq!(
        rows.iter()
            .map(|row| (row["type"].as_str().unwrap(), row["at"].as_i64().unwrap()))
            .collect::<Vec<_>>(),
        [
            ("decision", now + 3_000),
            ("event", now + 3_000),
            ("event", now + 3_000),
            ("event", now + 2_000),
            ("decision", now + 1_000),
            ("event", now + 1_000)
        ],
        "newest first, a decision before an event at one instant"
    );
    for row in rows {
        let expected = if row["type"] == "decision" {
            DECISION_ROW_KEYS
        } else {
            EVENT_ROW_KEYS
        };
        assert_eq!(keys_of(row), expected, "{row}");
    }
    assert_eq!(
        (rows[0]["request_id"].as_str(), rows[0]["kind"].as_str()),
        (Some("r2"), Some("placed"))
    );
    assert_eq!(rows[0]["account_id"], "direct");
    // The two events at `now + 3_000` keep the order they were written in, which the bus leaves open, so the
    // cooldown's row is found by its kind.
    let cleared = rows
        .iter()
        .find(|row| row["kind"] == "cooldown_cleared")
        .expect("the cooldown's clearing is on the page");
    assert_eq!(cleared["detail"], serde_json::json!({ "scope": "account" }));
    assert!(page["next_cursor"].is_null());
    assert!(
        page.get("counts").is_none(),
        "counts are answered under a request filter alone"
    );
}

#[tokio::test]
async fn the_routing_log_pages_through_its_cursor() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    routed(&parts, &cookie).await;
    let now = common::NOW;
    decide(&parts, "r1", 1, 1, now + 1_000).await;
    decide(&parts, "r2", 1, 1, now + 4_000).await;
    parts
        .ledger
        .record(routing_event(now + 2_000, "cooldown_set"));
    parts
        .ledger
        .record(routing_event(now + 3_000, "cooldown_cleared"));
    // A millisecond past `now`, the instant the store stamped the pool and the key with, so their registry rows stay
    // off the pages.
    let range = format!("from={}&to={}", now + 1, now + 10_000);
    wait_json(
        &parts.app,
        &format!("/admin/routing-log?{range}"),
        &cookie,
        |v| v["rows"].as_array().is_some_and(|rows| rows.len() == 6),
    )
    .await;
    let first = json(
        get(
            &parts.app,
            &format!("/admin/routing-log?{range}&limit=3"),
            Some(&cookie),
        )
        .await,
    )
    .await;
    let ats = |page: &serde_json::Value| {
        page["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["at"].as_i64().unwrap())
            .collect::<Vec<_>>()
    };
    // Each placement pins its session, so a `pin_created` event lands at the instant of its decision.
    assert_eq!(ats(&first), [now + 4_000, now + 4_000, now + 3_000]);
    let cursor = first["next_cursor"]
        .as_str()
        .expect("three rows lie past the first page");
    let second = json(
        get(
            &parts.app,
            &format!("/admin/routing-log?{range}&limit=3&cursor={cursor}"),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(ats(&second), [now + 2_000, now + 1_000, now + 1_000]);
    assert!(
        second["next_cursor"].is_null(),
        "the last page names no cursor"
    );
}

#[tokio::test]
async fn the_routing_log_refuses_an_unknown_kind_a_bad_time_a_bad_cursor_and_a_limit_out_of_range()
{
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    for (query, error) in [
        ("kinds=placed,bogus", "unknown kind bogus"),
        ("from=yesterday", "from is not a time"),
        ("to=2026-13-40T00:00:00Z", "to is not a time"),
        ("cursor=abc", "cursor is <at>:<rank>:<id>"),
        ("cursor=100:2:r1/1", "cursor is <at>:<rank>:<id>"),
        ("limit=0", "limit is 1 to 200"),
        ("limit=201", "limit is 1 to 200"),
    ] {
        let refused = get(
            &parts.app,
            &format!("/admin/routing-log?{query}"),
            Some(&cookie),
        )
        .await;
        assert_eq!(refused.status(), 400, "{query}");
        assert_eq!(json(refused).await["error"], error, "{query}");
    }
    let refused = get(&parts.app, "/admin/routing-log?limit=many", Some(&cookie)).await;
    assert_eq!(refused.status(), 400);
    let error = json(refused).await["error"].clone();
    assert!(
        error
            .as_str()
            .is_some_and(|text| text.starts_with("limit: ")),
        "a limit that is no number names the value: {error}"
    );
    for query in ["limit=1", "limit=200", "kinds=probe,warm_prefix_expired"] {
        assert_eq!(
            get(
                &parts.app,
                &format!("/admin/routing-log?{query}"),
                Some(&cookie)
            )
            .await
            .status(),
            200,
            "{query}"
        );
    }
}

#[tokio::test]
async fn the_routing_log_filters_on_the_stream_interrupted_kind() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    parts.ledger.record(Record::Event(EventRecord {
        at: now - 2_000,
        kind: "stream_interrupted".into(),
        account_id: Some("direct".into()),
        detail: Some(
            r#"{"code":"stream_cut","text":"malformed response: connection closed inside chunked body","bytes_relayed":42,"upstream_request_id":"req_up","attempt":1}"#
                .into(),
        ),
        request_id: Some("r1".into()),
        ..Default::default()
    }));
    parts
        .ledger
        .record(routing_event(now - 1_000, "cooldown_set"));
    let route = |kinds: &str| {
        format!(
            "/admin/routing-log?from={}&to={}&kinds={kinds}",
            now - 10_000,
            now - 1
        )
    };
    let first = get(&parts.app, &route("stream_interrupted"), Some(&cookie)).await;
    let status = first.status();
    assert_eq!(status, 200, "{}", json(first).await);
    // Both rows landed before the filtered read, so the cooldown's absence is the filter's.
    wait_json(
        &parts.app,
        &route("cooldown_set,stream_interrupted"),
        &cookie,
        |v| v["rows"].as_array().is_some_and(|rows| rows.len() == 2),
    )
    .await;
    let page = json(get(&parts.app, &route("stream_interrupted"), Some(&cookie)).await).await;
    let rows = page["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|row| (
                row["type"].as_str(),
                row["kind"].as_str(),
                row["request_id"].as_str()
            ))
            .collect::<Vec<_>>(),
        [(Some("event"), Some("stream_interrupted"), Some("r1"))],
        "the cut's row alone, the cooldown left out"
    );
    assert_eq!(rows[0]["detail"]["code"], "stream_cut");
}

#[tokio::test]
async fn an_empty_kinds_reads_as_every_kind() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    routed(&parts, &cookie).await;
    let now = common::NOW;
    decide(&parts, "r1", 1, 1, now - 3_000).await;
    // A warm prefix expiry, the kind a narrower set would drop, so the row proves an absent and an emptied kinds read
    // one set, every kind.
    parts
        .ledger
        .record(routing_event(now - 2_000, "warm_prefix_expired"));
    parts
        .ledger
        .record(routing_event(now - 1_000, "cooldown_set"));
    // The window closes a millisecond before `now`, the instant the store stamped the pool and the key with, so
    // their registry rows cannot land between the two reads.
    let window = format!("from={}&to={}", now - 10_000, now - 1);
    // The placement pins its session, so its `pin_created` event is a row beside its decision.
    let absent = wait_json(
        &parts.app,
        &format!("/admin/routing-log?{window}"),
        &cookie,
        |v| v["rows"].as_array().is_some_and(|rows| rows.len() == 4),
    )
    .await;
    let emptied = json(
        get(
            &parts.app,
            &format!("/admin/routing-log?{window}&kinds="),
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        emptied["rows"], absent["rows"],
        "an empty kinds answers the page an absent one does"
    );
}

#[tokio::test]
async fn the_routing_log_keeps_one_agents_decisions_and_events_under_agent_id() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    routed(&parts, &cookie).await;
    let now = common::NOW;
    // The selection runs for the main agent, so its decision and its placement's `pin_created` event both name `main`.
    decide(&parts, "r1", 1, 1, now - 3_000).await;
    // A subagent's release, and a prefix expiry, which names the conversation and no agent.
    for (at, kind, agent) in [
        (now - 2_000, "pin_released", Some("agent-7")),
        (now - 1_000, "warm_prefix_expired", None),
    ] {
        parts.ledger.record(Record::Event(EventRecord {
            at,
            kind: kind.into(),
            account_id: Some("direct".into()),
            session_id: Some("s-r1".into()),
            agent_id: agent.map(String::from),
            ..Default::default()
        }));
    }
    // The window closes a millisecond before `now`, the instant the store stamped the pool and the key with, so
    // their registry rows stay off the page.
    let window = format!("from={}&to={}", now - 10_000, now - 1);
    wait_json(
        &parts.app,
        &format!("/admin/routing-log?{window}"),
        &cookie,
        |v| v["rows"].as_array().is_some_and(|rows| rows.len() == 4),
    )
    .await;
    let rows_of = |agent_id: &'static str| {
        let app = parts.app.clone();
        let cookie = cookie.clone();
        let window = window.clone();
        async move {
            let page = json(
                get(
                    &app,
                    &format!("/admin/routing-log?{window}&agent_id={agent_id}"),
                    Some(&cookie),
                )
                .await,
            )
            .await;
            page["rows"]
                .as_array()
                .unwrap_or_else(|| panic!("a page of rows: {page}"))
                .iter()
                .map(|row| {
                    (
                        row["type"].as_str().unwrap().to_string(),
                        row["kind"].as_str().unwrap().to_string(),
                    )
                })
                .collect::<Vec<_>>()
        }
    };
    let pair = |kind_of_row: &str, kind: &str| (kind_of_row.to_string(), kind.to_string());
    assert_eq!(
        rows_of("main").await,
        [pair("decision", "placed"), pair("event", "pin_created")],
        "the main agent's decision and event, the subagent's event and the session-level event left out"
    );
    assert_eq!(
        rows_of("agent-7").await,
        [pair("event", "pin_released")],
        "the subagent's own event alone"
    );
}

#[tokio::test]
async fn the_routing_log_refuses_a_filter_outside_its_keys() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let refused = get(&parts.app, "/admin/routing-log?statuses=429", Some(&cookie)).await;
    assert_eq!(refused.status(), 400);
    let error = json(refused).await["error"].clone();
    assert!(
        error
            .as_str()
            .is_some_and(|text| text.starts_with("statuses: ")),
        "a filter the route does not read is refused rather than ignored: {error}"
    );
}

#[tokio::test]
async fn a_missing_record_answers_404() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let missing = get(
        &parts.app,
        "/admin/requests/r-none/decisions/1",
        Some(&cookie),
    )
    .await;
    assert_eq!(missing.status(), 404);
    assert_eq!(
        json(missing).await["error"],
        "no decision 1 for request r-none"
    );
}

#[tokio::test]
async fn a_decision_seq_that_is_no_sequence_number_answers_400() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    for seq in ["first", "-1", "1.5"] {
        let path = format!("/admin/requests/r-none/decisions/{seq}");
        let refused = get(&parts.app, &path, Some(&cookie)).await;
        assert_eq!(refused.status(), 400, "{path}");
        assert_eq!(
            json(refused).await["error"],
            "seq is the decision's sequence number",
            "{path}"
        );
    }
}

#[tokio::test]
async fn the_sessions_route_and_a_decision_record_name_why_the_pin_was_stamped() {
    // The router loads the pins at spawn, so the pool, the key and the pin are written through one harness and the
    // store is handed to the one under test.
    let seed = common::admin_parts_full().await;
    let seeding = login(&seed.app, "admin-secret").await;
    routed(&seed, &seeding).await;
    let now = common::NOW;
    let stamped = phoebis_store::PinRow {
        key_id: "desktop".into(),
        session_id: "s1".into(),
        agent_id: "main".into(),
        model: "claude-sonnet-5".into(),
        account_id: "direct".into(),
        epoch: 1,
        created_at: now - 60_000,
        last_used_at: now - 5,
        key_generation: common::generation(&seed.store, "desktop"),
        incarnation: 1,
        burn: phoebis_store::PinBurn::default(),
        burn_at: None,
        burn_banded: phoebis_store::PinBurn::default(),
        burn_fast: phoebis_store::PinBurn::default(),
        burn_unmetered: phoebis_store::PinBurn::default(),
        burn_unmetered_model: None,
        last_input_tokens: 0,
        last_refresh_at: now - 5,
        cache_ttl_ms: 300_000,
        shed: Some(ShedStamp {
            from: "business".into(),
            at: now - 60_000,
            reason: Some("cooldown".into()),
        }),
        static_hash: None,
        tail_hash: None,
        lane: phoebis_routing::lane_key("claude-sonnet-5", "standard", "none", "-"),
        entrypoint: None,
        mark: None,
        auxiliary_only: false,
        effort: None,
        ended: false,
        thinking_sums: Default::default(),
        bind: None,
        compacted: false,
        parent_agent_id: None,
        marker: None,
        keepalive_stopped: false,
    };
    seed.store.upsert_pin(&stamped).unwrap();
    // A round marked the second session's pin on the subscription account it still stands on, and no move stamped it.
    seed.store
        .upsert_pin(&phoebis_store::PinRow {
            session_id: "s2".into(),
            account_id: "business".into(),
            shed: None,
            mark: Some(PinMark {
                at: now - 30_000,
                on: "business".into(),
                window: "five_hour".into(),
                source: None,
            }),
            ..stamped.clone()
        })
        .unwrap();
    let parts = common::admin_parts_full_on(seed.store.clone(), seed.clock_cell.clone()).await;
    let cookie = login(&parts.app, "admin-secret").await;
    let sessions = json(get(&parts.app, "/admin/sessions", Some(&cookie)).await).await;
    let row_of = |session: &str| {
        sessions["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["session_id"] == session)
            .unwrap_or_else(|| panic!("no row for {session}: {sessions}"))
            .clone()
    };
    let row = row_of("s1");
    let stamp_and_mark =
        |row: &serde_json::Value| ["shed", "mark"].map(|member| row[member].clone());
    let null = serde_json::Value::Null;
    assert_eq!(
        stamp_and_mark(&row),
        [
            serde_json::json!({"from": "business", "at": now - 60_000, "reason": "cooldown"}),
            null.clone(),
        ],
        "the row names the stamp's word beside the account the pin left and its instant, and no mark: {row}"
    );
    let marked = row_of("s2");
    assert_eq!(
        stamp_and_mark(&marked),
        [
            null.clone(),
            serde_json::json!({"on": "business", "at": now - 30_000, "window": "five_hour"}),
        ],
        "a marked pin with no stamp reads the mark it stands under and no move: {marked}"
    );
    let answer = parts
        .router
        .select(phoebis_routing::SelectRequest {
            session_id: "s1".into(),
            marker: true,
            ..select_request(&parts, "r1", 1, 1, now)
        })
        .await
        .unwrap();
    assert!(
        matches!(answer.result, phoebis_routing::SelectResult::Selected(_)),
        "the pin renews"
    );
    let record = wait_json(&parts.app, "/admin/requests/r1/decisions/1", &cookie, |v| {
        !v["pin"].is_null()
    })
    .await;
    assert_eq!(
        record["pin"]["shed"],
        serde_json::json!({ "from": "business", "at": now - 60_000, "reason": "cooldown" }),
        "the record's pin block carries the word on the wire"
    );
}

#[tokio::test]
async fn a_decision_record_answers_record_v3_with_its_completion() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    routed(&parts, &cookie).await;
    let now = common::NOW;
    decide(&parts, "r1", 1, 1, now).await;
    parts
        .ledger
        .record(answered("r1", now, &[(200, Some(700))]));
    let record = wait_json(&parts.app, "/admin/requests/r1/decisions/1", &cookie, |v| {
        v["outcome"]["completion"]["status"] == 200
    })
    .await;
    assert_eq!(
        keys_of(&record),
        [
            "request_id",
            "seq",
            "version",
            "request",
            "pin",
            "pin_reason",
            "settings",
            "candidates",
            "walk",
            "outcome"
        ]
    );
    assert_eq!(
        (&record["request_id"], &record["seq"], &record["version"]),
        (
            &serde_json::json!("r1"),
            &serde_json::json!(1),
            &serde_json::json!(3)
        )
    );
    assert_eq!(record["outcome"]["kind"], "placed");
    assert_eq!(
        record["outcome"]["completion"],
        serde_json::json!({
            "status": 200,
            "cache_read_tokens": 700,
            "input_tokens": 2_000,
            "cache_write_tokens": 0,
            "promised_tokens": null,
            "hit": true,
            "held_ms": null,
            "freed": false,
            "cache_map_written": null,
            "completed_at": now + 1_000,
            "input_transformations": null,
        })
    );
}

#[tokio::test]
async fn the_routing_log_s_decision_row_and_record_read_the_answering_attempt_after_a_retry_in_place(
) {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    routed(&parts, &cookie).await;
    let now = common::NOW;
    decide(&parts, "r1", 1, 1, now).await;
    // The same decision's account answered a 429 and, retried in place, a 200.
    parts
        .ledger
        .record(answered("r1", now, &[(429, None), (200, Some(900))]));
    let page = wait_json(
        &parts.app,
        &format!("/admin/routing-log?from={now}&to={now}&request=r1"),
        &cookie,
        |v| v["rows"][0]["status"] == 200,
    )
    .await;
    let row = &page["rows"][0];
    assert_eq!(
        (&row["attempt"], &row["attempt_count"], &row["status"]),
        (
            &serde_json::json!(1),
            &serde_json::json!(2),
            &serde_json::json!(200)
        ),
        "the row keeps its own attempt and reads the attempt that answered"
    );
    assert_eq!(
        row["cache"],
        serde_json::json!({ "hit": true, "read_tokens": 900, "promised_tokens": null, "input_tokens": 2_000 })
    );
    assert_eq!(
        page["counts"],
        serde_json::json!({ "decisions": 1, "events": 0 })
    );
    let record = json(get(&parts.app, "/admin/requests/r1/decisions/1", Some(&cookie)).await).await;
    let completion = &record["outcome"]["completion"];
    assert_eq!(
        (
            &completion["status"],
            &completion["cache_read_tokens"],
            &completion["completed_at"]
        ),
        (
            &serde_json::json!(200),
            &serde_json::json!(900),
            &serde_json::json!(now + 2_000)
        )
    );
}

/// A selection of `s1` through the harness's router as the relay asks for it, at `at`, with the accounts the request
/// already tried and the holds it waited through.
async fn select_s1(
    parts: &common::Full,
    request_id: &str,
    seq: u32,
    at: i64,
    attempted: &[&str],
    holds: Vec<phoebis_routing::HoldFacts>,
) -> phoebis_routing::SelectResult {
    let snapshot = parts.router.snapshot();
    let key = snapshot
        .key("desktop")
        .expect("the key is in the snapshot")
        .clone();
    let candidates =
        phoebis_routing::resolve(&snapshot, &key, "claude-sonnet-5", "claude-sonnet-5")
            .expect("the pool allows the model");
    parts
        .router
        .select(phoebis_routing::SelectRequest {
            request_id: request_id.into(),
            attempt: 1,
            seq,
            key_id: "desktop".into(),
            key_generation: common::generation(&parts.store, "desktop"),
            agent_id: "main".into(),
            session_id: "s1".into(),
            canonical_model: "claude-sonnet-5".into(),
            folded_model: "claude-sonnet-5".into(),
            candidates,
            portability: phoebis_routing::Portability::Portable,
            bind_cause: None,
            credit_account: None,
            attempted: attempted.iter().map(|a| a.to_string()).collect(),
            now: at,
            received_at: at,
            fallback_ms: 60_000,
            revision: snapshot.revision,
            probe: None,
            count: false,
            request_class: None,
            context_compacted: false,
            boundaries: std::sync::Arc::from([]),
            client: phoebis_routing::ClientClass::ClaudeCode,
            entrypoint: None,
            static_boundaries: std::sync::Arc::from([]),
            marker: false,
            parent_agent_id: None,
            failed_over: None,
            pin_ended: false,
            keepalive_stopped: false,
            holds,
            dialed: false,
            held_out: false,
            lane: phoebis_routing::lane_key("claude-sonnet-5", "standard", "none", "-"),
            fast: false,
            classifier: false,
            body_tokens: 0,
            effort: None,
        })
        .await
        .unwrap()
        .result
}

#[tokio::test]
async fn the_routing_log_reads_a_rewrite_hold_and_the_request_it_waited_for() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    // The harness's other account is unpaired, so the session's second landing needs a sibling of its own.
    parts
        .store
        .insert_account(&AccountRow {
            label: "Sibling".into(),
            ..AccountRow::for_tests("sibling", AccountKind::ApiKey)
        })
        .unwrap();
    parts
        .store
        .set_api_key_secret(
            "sibling",
            &phoebis_store::Secret::new("sk-ant-api03-SIBLING"),
        )
        .unwrap();
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","slow_down_hold_seconds":120,"members":[{"account_id":"direct","priority":0},{"account_id":"sibling","priority":1}]}"#,
        Some(&cookie),
    )
    .await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let now = common::NOW;
    let placed = select_s1(&parts, "r0", 1, now - 1_000, &[], Vec::new()).await;
    assert!(
        matches!(&placed, phoebis_routing::SelectResult::Selected(sel) if sel.account.id == "direct"),
        "s1 pins direct: {placed:?}"
    );
    // The relay passed direct over for r1, so r1 lands the session on the sibling.
    let landed = select_s1(&parts, "r1", 1, now, &["direct"], Vec::new()).await;
    assert!(
        matches!(&landed, phoebis_routing::SelectResult::Selected(sel) if sel.left.as_deref() == Some("direct")),
        "r1 leaves direct: {landed:?}"
    );
    let hold = match select_s1(&parts, "r2", 1, now + 200, &[], Vec::new()).await {
        phoebis_routing::SelectResult::Held(hold) => hold,
        other => panic!("the session's next request waits for r1's head, not {other:?}"),
    };
    let renewed = select_s1(
        &parts,
        "r2",
        2,
        now + 1_200,
        &[],
        vec![phoebis_routing::HoldFacts {
            held_ms: 1_000,
            ..hold
        }],
    )
    .await;
    assert!(
        matches!(&renewed, phoebis_routing::SelectResult::Selected(sel) if sel.trace.renewed),
        "{renewed:?}"
    );
    wait_json(
        &parts.app,
        &format!("/admin/routing-log?from={now}&to={}&request=r2", now + 200),
        &cookie,
        |v| v["rows"][0]["kind"] == "held",
    )
    .await;
    let held = json(get(&parts.app, "/admin/requests/r2/decisions/1", Some(&cookie)).await).await;
    let hold = &held["outcome"]["hold"];
    assert_eq!(
        (
            &hold["reason"],
            &hold["waits_for"],
            &hold["until"],
            &hold["bound_ms"]
        ),
        (
            &serde_json::json!("rewrite"),
            &serde_json::json!("r1"),
            &serde_json::json!(now + 120_000),
            &serde_json::json!(120_000)
        )
    );
    for figure in ["factor", "speed", "stretch_ms", "threshold_ms", "cycle_ms"] {
        assert!(hold[figure].is_null(), "{figure} is null: {hold}");
    }
    let renewal = wait_json(&parts.app, "/admin/requests/r2/decisions/2", &cookie, |v| {
        v["outcome"]["kind"] == "renewed"
    })
    .await;
    let waited = &renewal["request"]["holds"][0];
    assert_eq!(
        (&waited["reason"], &waited["waits_for"], &waited["held_ms"]),
        (
            &serde_json::json!("rewrite"),
            &serde_json::json!("r1"),
            &serde_json::json!(1_000)
        ),
        "the renewal names the wait it followed: {renewal}"
    );
    assert_eq!(renewal["outcome"]["hold"], serde_json::Value::Null);
    assert_eq!(
        renewal["outcome"]["cohort_hold"],
        serde_json::json!({
            "waited_on": [hold["account_id"]],
            "cohort": hold["cohort"],
            "held_ms": 1_000,
            "waits": [{"reason": "rewrite", "held_ms": 1_000}],
        }),
        "the renewal sums the wait it followed on the account and in the cohort the hold named: {renewal}"
    );
}

#[tokio::test]
async fn the_request_s_events_carry_their_three_columns() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    parts
        .ledger
        .record(record("r1", now, "claude-sonnet-5", "s1"));
    parts.ledger.record(Record::Event(EventRecord {
        at: now + 100,
        kind: "window_spent".into(),
        account_id: Some("business".into()),
        pool_id: Some("main".into()),
        agent_id: Some("main".into()),
        request_id: Some("r1".into()),
        session_id: Some("s1".into()),
        detail: Some(r#"{"window":"five_hour","source_request_id":"r1"}"#.into()),
        ..Default::default()
    }));
    let shown = wait_json(&parts.app, "/admin/requests/r1", &cookie, |v| {
        v["events"].as_array().is_some_and(|e| !e.is_empty())
    })
    .await;
    let event = &shown["events"][0];
    assert_eq!(
        (&event["pool_id"], &event["agent_id"], &event["request_id"]),
        (
            &serde_json::json!("main"),
            &serde_json::json!("main"),
            &serde_json::json!("r1")
        )
    );
}

#[tokio::test]
async fn the_system_page_counts_the_refusals_the_router_s_mailbox_refused() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(system["router"]["dropped_refusals"], 0);
    // A stopped router's closed mailbox refuses the record.
    parts.router.shutdown().await.unwrap();
    parts.router.record_refusal(
        phoebis_routing::RefusedRequest {
            request_id: "r-refused".into(),
            attempt: 1,
            seq: 1,
            at: common::NOW,
            key_id: "desktop".into(),
            key_generation: 1,
            agent_id: "main".into(),
            parent_agent_id: None,
            session_id: None,
            request_class: None,
            canonical_model: "claude-sonnet-5-5".into(),
            lane: Default::default(),
            flags: Default::default(),
            chain: Default::default(),
            attempted: Vec::new(),
            holds: Vec::new(),
            client: phoebis_routing::ClientClass::ClaudeCode,
            client_version: None,
        },
        phoebis_routing::RefusalFacts {
            kind: "guardrail",
            code: "guardrail_blocked",
            reason: "a block".into(),
        },
    );
    let system = json(get(&parts.app, "/admin/system", Some(&cookie)).await).await;
    assert_eq!(system["router"]["dropped_refusals"], 1, "{system}");
}
