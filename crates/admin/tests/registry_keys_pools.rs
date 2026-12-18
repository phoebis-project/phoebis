mod common;
use std::time::Duration;

use common::{delete, get, json, login, patch, post, put};
use phoebis_store::AccountKind;

const HOUR: i64 = 3_600_000;

#[tokio::test]
async fn pools_are_created_edited_and_deleted_with_their_members_and_validation() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(&app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":1},{"account_id":"business","priority":0}]}"#, Some(&cookie)).await;
    assert_eq!(created.status(), 201);
    let body = json(created).await;
    assert_eq!(
        (
            body["affinity_ttl_seconds"].as_u64(),
            body["overage_policy"].as_str(),
            body["body_capture_hours"].as_u64()
        ),
        (Some(3600), Some("prefer_plan"), Some(0))
    );
    assert_eq!(
        body["members"][0]["account_id"], "business",
        "members sorted by priority"
    );
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"main","label":"x","strategy":"priority"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        409
    );
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"rr","label":"x","strategy":"round_robin"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        201
    );
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"p2","label":"x","strategy":"pace","affinity_ttl_seconds":30}"#,
            Some(&cookie)
        )
        .await
        .status(),
        400,
        "affinity is 0 or at least 60"
    );
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"p2","label":"x","strategy":"pace","body_capture_hours":100}"#,
            Some(&cookie)
        )
        .await
        .status(),
        400,
        "capped by body_capture_max_hours"
    );
    let patched = patch(&app, "/admin/pools/main", r#"{"affinity_ttl_seconds":0,"overage_policy":"never","model_rules":[{"pattern":"claude-opus-5"},{"pattern":"*","not":true}],"body_capture_hours":24}"#, Some(&cookie)).await;
    assert_eq!(patched.status(), 200);
    let body = json(patched).await;
    assert_eq!(
        (
            body["affinity_ttl_seconds"].as_u64(),
            body["overage_policy"].as_str(),
            body["model_rules"][0]["pattern"].as_str(),
            body["model_rules"][0]["not"].as_bool(),
            body["model_rules"][1]["pattern"].as_str(),
            body["model_rules"][1]["not"].as_bool(),
            body["body_capture_hours"].as_u64()
        ),
        (
            Some(0),
            Some("never"),
            Some("claude-opus-5"),
            Some(false),
            Some("*"),
            Some(true),
            Some(24)
        )
    );
    let empty_pattern = patch(
        &app,
        "/admin/pools/main",
        r#"{"model_rules":[{"pattern":""}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(empty_pattern.status(), 400);
    assert_eq!(
        json(empty_pattern).await["error"],
        "model_rules[0]: pattern is empty"
    );
    let triple_star = patch(
        &app,
        "/admin/pools/main",
        r#"{"model_rules":[{"pattern":"a***"}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(triple_star.status(), 400);
    assert_eq!(
        json(triple_star).await["error"],
        "model_rules[0]: pattern holds three stars in a row"
    );
    let members = put(
        &app,
        "/admin/pools/main/members",
        r#"{"members":[{"account_id":"direct","priority":0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(members.status(), 200);
    assert_eq!(json(members).await["members"].as_array().unwrap().len(), 1);
    assert_eq!(
        put(
            &app,
            "/admin/pools/main/members",
            r#"{"members":[{"account_id":"ghost","priority":0}]}"#,
            Some(&cookie)
        )
        .await
        .status(),
        404
    );
    let key = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(key.status(), 201);
    assert_eq!(
        delete(&app, "/admin/pools/main", Some(&cookie))
            .await
            .status(),
        409,
        "a pool with keys stays"
    );
    assert_eq!(
        delete(&app, "/admin/keys/desktop", Some(&cookie))
            .await
            .status(),
        204
    );
    let recreated = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(recreated.status(), 201);
    assert_eq!(
        delete(&app, "/admin/pools/main", Some(&cookie))
            .await
            .status(),
        409,
        "pool still has keys"
    );
    assert_eq!(
        delete(&app, "/admin/keys/desktop", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        delete(&app, "/admin/pools/main", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(get(&app, "/admin/pools", Some(&cookie)).await.status(), 200);
}

#[tokio::test]
async fn the_auto_mode_setting_round_trips_on_the_pool_and_the_key_and_a_wrong_type_is_refused() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let pool = json(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"main","label":"Main","strategy":"priority"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(pool["auto_mode_server"], true, "a new pool is on");
    let pool = json(
        patch(
            &app,
            "/admin/pools/main",
            r#"{"auto_mode_server":false}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(pool["auto_mode_server"], false);
    let key = json(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (&key["auto_mode_server"], &key["effective_auto_mode_server"]),
        (&serde_json::Value::Null, &serde_json::json!(false)),
        "a new key inherits the pool's"
    );
    let key = json(
        patch(
            &app,
            "/admin/keys/desktop",
            r#"{"auto_mode_server":true}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (&key["auto_mode_server"], &key["effective_auto_mode_server"]),
        (&serde_json::json!(true), &serde_json::json!(true)),
        "on overrides a pool off"
    );
    let key = json(
        patch(
            &app,
            "/admin/keys/desktop",
            r#"{"auto_mode_server":null}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (&key["auto_mode_server"], &key["effective_auto_mode_server"]),
        (&serde_json::Value::Null, &serde_json::json!(false)),
        "null inherits the pool's again"
    );
    let refused = patch(
        &app,
        "/admin/keys/desktop",
        r#"{"auto_mode_server":"yes"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("auto_mode_server must be true, false, or null")
    );
    let refused = patch(
        &app,
        "/admin/pools/main",
        r#"{"auto_mode_server":null}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("auto_mode_server must be true or false")
    );
}

#[tokio::test]
async fn a_new_key_has_both_companion_permissions_and_an_unknown_word_is_refused() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let created = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(
        json(created).await["companion_permissions"],
        serde_json::json!(["allowance", "keepalive"])
    );
    let refused = patch(
        &app,
        "/admin/keys/desktop",
        r#"{"companion_permissions":["allowance","events"]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("companion_permissions holds allowance and keepalive, not events")
    );
}

#[tokio::test]
async fn a_patch_without_the_permission_set_leaves_it_as_stored() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let narrowed = patch(
        &app,
        "/admin/keys/desktop",
        r#"{"companion_permissions":["allowance"]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(narrowed.status(), 200);
    assert_eq!(
        json(narrowed).await["companion_permissions"],
        serde_json::json!(["allowance"])
    );
    let renamed = json(
        patch(
            &app,
            "/admin/keys/desktop",
            r#"{"label":"Laptop"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        renamed["companion_permissions"],
        serde_json::json!(["allowance"]),
        "an edit that leaves the field out keeps the stored set"
    );
}

#[tokio::test]
async fn keys_are_issued_once_rotated_revoked_and_never_shown_again() {
    let (app, _up, _store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","body_capture_hours":12}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"nope"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        404
    );
    let created = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main","notes":"laptop in the study"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(created.headers().get("cache-control").unwrap(), "no-store");
    let body = json(created).await;
    let secret = body["secret"].as_str().unwrap().to_string();
    assert!(
        secret.starts_with("phoebis-") && secret.len() == 8 + 43,
        "phoebis- plus 32 bytes of base64url without padding"
    );
    assert_eq!(
        body["prefix"].as_str().unwrap(),
        &secret[8..16],
        "the eight characters after phoebis-"
    );
    assert_eq!(
        (
            body["body_capture_hours"].is_null(),
            body["effective_body_capture_hours"].as_u64()
        ),
        (true, Some(12)),
        "null inherits the pool"
    );
    let listed = json(get(&app, "/admin/keys", Some(&cookie)).await).await;
    assert!(
        listed["keys"][0].get("secret").is_none()
            && listed["keys"][0].get("secret_digest").is_none()
    );
    assert!(!listed.to_string().contains(&secret));
    let patched = json(
        patch(
            &app,
            "/admin/keys/desktop",
            r#"{"body_capture_hours":0,"model_rules":[{"pattern":"claude-sonnet-5"}],"model_rules_mode":"replace","long_context_twins":false}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            patched["body_capture_hours"].as_u64(),
            patched["effective_body_capture_hours"].as_u64(),
            patched["model_rules"][0]["pattern"].as_str(),
            patched["model_rules_mode"].as_str(),
            patched["long_context_twins"].as_bool(),
        ),
        (
            Some(0),
            Some(0),
            Some("claude-sonnet-5"),
            Some("replace"),
            Some(false)
        )
    );
    let bad_mode = patch(
        &app,
        "/admin/keys/desktop",
        r#"{"model_rules_mode":"other"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(bad_mode.status(), 400);
    assert_eq!(
        json(bad_mode).await["error"],
        "model_rules_mode is extend or replace"
    );
    assert_eq!(
        patch(
            &app,
            "/admin/keys/desktop",
            r#"{"body_capture_hours":500}"#,
            Some(&cookie)
        )
        .await
        .status(),
        400
    );
    let rotated = json(post(&app, "/admin/keys/desktop/rotate", "", Some(&cookie)).await).await;
    let second = rotated["secret"].as_str().unwrap().to_string();
    assert_ne!(second, secret);
    assert!(rotated["rotated_at"].is_number());
    assert!(
        router.snapshot().authenticate(&secret, common::NOW).is_ok(),
        "the rotation dialog promises the old secret a grace window"
    );
    assert!(router
        .snapshot()
        .authenticate(&secret, common::NOW + phoebis_store::ROTATION_GRACE_MS)
        .is_err());
    assert_eq!(
        post(&app, "/admin/keys/desktop/revoke", "", Some(&cookie))
            .await
            .status(),
        204
    );
    assert!(router
        .snapshot()
        .authenticate(&secret, common::NOW)
        .is_err());
    assert!(router
        .snapshot()
        .authenticate(&secret, common::NOW + phoebis_store::ROTATION_GRACE_MS)
        .is_err());
    assert_eq!(
        post(&app, "/admin/keys/desktop/rotate", "", Some(&cookie))
            .await
            .status(),
        409,
        "a revoked key cannot be rotated"
    );
    assert_eq!(
        patch(
            &app,
            "/admin/keys/desktop",
            r#"{"enabled":true}"#,
            Some(&cookie)
        )
        .await
        .status(),
        409,
        "or re-enabled"
    );
}

#[tokio::test]
async fn the_key_list_counts_live_sessions_still_on_the_secret_a_rotation_retired() {
    use phoebis_ledger::{Record, RequestRecord};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let created = json(
        post(
            &parts.app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let old_secret = created["secret"].as_str().unwrap().to_string();
    let generation = common::generation(&parts.store, "desktop");

    let rotated =
        json(post(&parts.app, "/admin/keys/desktop/rotate", "", Some(&cookie)).await).await;
    let r1 = rotated["rotated_at"].as_i64().unwrap();

    for (id, session, retired) in [("req1", "s1", true), ("req2", "s2", false)] {
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                id: id.into(),
                received_at: common::NOW,
                key_id: Some("desktop".into()),
                key_generation: generation,
                session_id: Some(session.into()),
                model: "claude-sonnet-5".into(),
                canonical_model: "claude-sonnet-5".into(),
                kind: "inference".into(),
                origin: "client".into(),
                outcome: "succeeded".into(),
                presented_retired: retired,
                rotation_at: Some(r1),
                ..Default::default()
            },
            attempts: vec![],
            bodies: None,
        });
    }
    let keys = common::wait_json(&parts.app, "/admin/keys", &cookie, |v| {
        v["keys"][0]["sessions_on_retired_secret"] == 1
    })
    .await;
    assert_eq!(keys["keys"][0]["sessions_on_retired_secret"], 1);
    assert!(keys["keys"][0]["retired_secret_last_used_at"].is_null());

    // Relay a request through the proxy listener with the secret the rotation just retired, the same
    // authenticate-and-touch path a real client's request takes.
    use tower::ServiceExt;
    let proxy = phoebis_relay::router(parts.relay.clone());
    let request = axum::http::Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", &old_secret)
        .header("content-type", "application/json")
        .header("user-agent", "claude-cli/2.1.269 (external, sdk-cli)")
        .header("x-claude-code-session-id", "s1")
        .header("x-claude-code-request-class", "main")
        .body(axum::body::Body::from(
            r#"{"model":"claude-sonnet-5","max_tokens":1,"messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#,
        ))
        .unwrap();
    let _ = proxy.oneshot(request).await.unwrap();
    fake_upstream::wait_for(std::time::Duration::from_secs(2), || {
        parts
            .store
            .api_key("desktop")
            .unwrap()
            .unwrap()
            .retired_secret_last_used_at
            .is_some()
            .then_some(())
    })
    .await;
    assert!(
        json(get(&parts.app, "/admin/keys", Some(&cookie)).await).await["keys"][0]
            ["retired_secret_last_used_at"]
            .is_number()
    );

    // Still inside the first grace, a second rotation clears the count and the stamp: the one session's
    // newest request presented the secret the first rotation retired, which the second no longer accepts.
    parts
        .clock_cell
        .fetch_add(1_000, std::sync::atomic::Ordering::SeqCst);
    let rotated2 =
        json(post(&parts.app, "/admin/keys/desktop/rotate", "", Some(&cookie)).await).await;
    let r2 = rotated2["rotated_at"].as_i64().unwrap();
    assert!(r2 > r1 && r2 < r1 + phoebis_store::ROTATION_GRACE_MS);
    let keys = json(get(&parts.app, "/admin/keys", Some(&cookie)).await).await;
    assert_eq!(keys["keys"][0]["sessions_on_retired_secret"], 0);
    assert!(keys["keys"][0]["retired_secret_last_used_at"].is_null());

    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "req3".into(),
            received_at: common::NOW,
            key_id: Some("desktop".into()),
            key_generation: generation,
            session_id: Some("s3".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            outcome: "succeeded".into(),
            presented_retired: true,
            rotation_at: Some(r2),
            ..Default::default()
        },
        attempts: vec![],
        bodies: None,
    });
    let keys = common::wait_json(&parts.app, "/admin/keys", &cookie, |v| {
        v["keys"][0]["sessions_on_retired_secret"] == 1
    })
    .await;
    assert_eq!(keys["keys"][0]["sessions_on_retired_secret"], 1);
}

#[tokio::test]
async fn a_revoke_whose_reload_fails_answers_503_and_the_old_secret_is_refused_only_once_the_reload_succeeds(
) {
    let (app, _up, store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let created = json(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let secret = created["secret"].as_str().unwrap().to_string();
    assert!(router.snapshot().authenticate(&secret, common::NOW).is_ok());
    store.debug_fail_next_load();
    let revoked = post(&app, "/admin/keys/desktop/revoke", "", Some(&cookie)).await;
    assert_eq!(revoked.status(), 503);
    assert_eq!(
        revoked.headers().get("x-phoebis-error-code").unwrap(),
        "registry_unavailable"
    );
    assert!(
        store
            .api_key("desktop")
            .unwrap()
            .unwrap()
            .revoked_at
            .is_some(),
        "the row was written"
    );
    assert!(
        router.snapshot().authenticate(&secret, common::NOW).is_ok(),
        "the old snapshot still authenticates the revoked secret, which is what the 503 says"
    );
    router.reload().await.unwrap();
    assert!(
        router
            .snapshot()
            .authenticate(&secret, common::NOW)
            .is_err(),
        "the next successful reload publishes the revocation"
    );
}

/// A session holds a pin per model. The row shows one of them, so it shows the pin the caller used last
/// rather than whichever model happens to sort last.
#[tokio::test]
async fn a_session_with_pins_on_two_models_shows_the_one_it_used_last() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    post(
        &first,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    // A pin belongs to the live key of its id, so the key exists before the pins do.
    post(
        &first,
        "/admin/keys",
        r#"{"id":"k","label":"k","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    for (model, account, epoch, last_used_at) in [
        ("claude-opus-5", "direct", 4, common::NOW - 5),
        ("claude-sonnet-4-5", "business", 3, common::NOW - 5_000),
    ] {
        store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: "k".into(),
                session_id: "s1".into(),
                agent_id: "main".into(),
                model: model.into(),
                account_id: account.into(),
                epoch,
                created_at: common::NOW - 10_000,
                last_used_at,
                key_generation: common::generation(&store, "k"),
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
                lane: phoebis_routing::lane_key(model, "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: true,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    let listed = json(get(&app, "/admin/sessions", Some(&cookie)).await).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "one row for the session");
    assert_eq!(
        (
            sessions[0]["model"].as_str(),
            sessions[0]["account_id"].as_str()
        ),
        (Some("claude-opus-5"), Some("direct")),
        "the row is the most recently used pin, not the alphabetically last model"
    );
}

/// The main agent's two pins are considered in the four-part key's sort order, model last; whichever pin the
/// caller used most recently still wins even when the older pin sorts first.
#[tokio::test]
async fn a_main_agents_two_pins_show_whichever_it_used_last_even_when_the_older_pin_sorts_first() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    post(
        &first,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &first,
        "/admin/keys",
        r#"{"id":"k","label":"k","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    for (model, account, epoch, last_used_at) in [
        ("claude-opus-5", "direct", 4, common::NOW - 5_000),
        ("claude-sonnet-4-5", "business", 3, common::NOW - 5),
    ] {
        store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: "k".into(),
                session_id: "s1".into(),
                agent_id: "main".into(),
                model: model.into(),
                account_id: account.into(),
                epoch,
                created_at: common::NOW - 10_000,
                last_used_at,
                key_generation: common::generation(&store, "k"),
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
                lane: phoebis_routing::lane_key(model, "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: true,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    let listed = json(get(&app, "/admin/sessions", Some(&cookie)).await).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "one row for the session");
    assert_eq!(
        (
            sessions[0]["model"].as_str(),
            sessions[0]["account_id"].as_str()
        ),
        (Some("claude-sonnet-4-5"), Some("business")),
        "the row is the most recently used pin, even though its model sorts after the older pin's"
    );
}

/// A subagent's pin never displaces the main agent's, however recently the subagent's was used; both still
/// count toward the row's agent total.
#[tokio::test]
async fn a_main_pin_beside_a_newer_subagent_pin_still_shows_the_main_pin_and_counts_both_agents() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    post(
        &first,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    post(
        &first,
        "/admin/keys",
        r#"{"id":"k","label":"k","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    for (agent_id, model, account, epoch, last_used_at) in [
        ("main", "claude-opus-5", "direct", 4, common::NOW - 5_000),
        (
            "worker",
            "claude-sonnet-4-5",
            "business",
            3,
            common::NOW - 5,
        ),
    ] {
        store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: "k".into(),
                session_id: "s1".into(),
                agent_id: agent_id.into(),
                model: model.into(),
                account_id: account.into(),
                epoch,
                created_at: common::NOW - 10_000,
                last_used_at,
                key_generation: common::generation(&store, "k"),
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
                lane: phoebis_routing::lane_key(model, "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: true,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    let listed = json(get(&app, "/admin/sessions", Some(&cookie)).await).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1, "one row for the session");
    assert_eq!(
        (
            sessions[0]["model"].as_str(),
            sessions[0]["account_id"].as_str(),
            sessions[0]["agents"].as_u64()
        ),
        (Some("claude-opus-5"), Some("direct"), Some(2)),
        "the main agent's own pin shows, and both agents count toward the row"
    );
}

#[tokio::test]
async fn sessions_list_live_pins_and_leave_out_a_pin_older_than_the_expiry() {
    let (_first, _up, store, _router) = common::admin_parts().await;
    // The pins' key and its pool are registered first: `RoutingState::purge` deletes a pin whose key it
    // cannot resolve, so without them the router's first tick races the list and wins about as often as
    // the runtime parks between the two.
    let secret = "phoebis-testkey0000000000000000000000000000000000";
    store
        .insert_pool(
            &phoebis_store::PoolRow {
                label: "Main".into(),
                strategy: phoebis_store::Strategy::Priority,
                overage_policy: phoebis_store::OveragePolicy::Allow,
                prefer_subscription: false,
                created_at: common::NOW,
                updated_at: common::NOW,
                ..phoebis_store::PoolRow::for_tests("main")
            },
            "test",
        )
        .unwrap();
    store
        .insert_api_key(
            &phoebis_store::ApiKeyRow {
                id: "k".into(),
                label: "k".into(),
                notes: None,
                pool_id: "main".into(),
                enabled: true,
                revoked_at: None,
                expires_at: None,
                model_rules: Vec::new(),
                model_rules_mode: phoebis_store::RulesMode::Extend,
                long_context_twins: true,
                companion_permissions: phoebis_store::CompanionPermissions::default(),
                body_capture_hours: None,
                secret_digest: store.api_key_digest(secret).to_vec(),
                prefix: phoebis_store::key_prefix(secret),
                incarnation: 1,
                created_at: common::NOW,
                updated_at: 0,
                rotated_at: None,
                last_used_at: None,
                retired_secret_last_used_at: None,
                auto_mode_server: None,
                feature_accounts: phoebis_store::KeyFeatureAccounts::default(),
            },
            "test",
        )
        .unwrap();
    store
        .upsert_pin(&phoebis_store::PinRow {
            key_id: "k".into(),
            session_id: "s1".into(),
            agent_id: "main".into(),
            model: "claude-sonnet-4-5".into(),
            account_id: "direct".into(),
            epoch: 3,
            created_at: common::NOW - 10,
            last_used_at: common::NOW - 5,
            key_generation: common::generation(&store, "k"),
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
            lane: phoebis_routing::lane_key("claude-sonnet-4-5", "standard", "none", "-"),
            entrypoint: None,
            mark: None,
            auxiliary_only: false,
            effort: None,
            ended: false,
            thinking_sums: Default::default(),
            bind: None,
            compacted: false,
            parent_agent_id: None,
            marker: true,
            keepalive_stopped: false,
        })
        .unwrap();
    store
        .upsert_pin(&phoebis_store::PinRow {
            key_id: "k".into(),
            session_id: "old".into(),
            agent_id: "main".into(),
            model: "claude-sonnet-4-5".into(),
            account_id: "direct".into(),
            epoch: 2,
            created_at: 0,
            last_used_at: common::NOW - 90_000_000,
            key_generation: common::generation(&store, "k"),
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
            lane: phoebis_routing::lane_key("claude-sonnet-4-5", "standard", "none", "-"),
            entrypoint: None,
            mark: None,
            auxiliary_only: false,
            effort: None,
            ended: false,
            thinking_sums: Default::default(),
            bind: None,
            compacted: false,
            parent_agent_id: None,
            marker: true,
            keepalive_stopped: false,
        })
        .unwrap();
    // A second app over the same store: its router task loads the pins the first one never saw.
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    let listed = json(get(&app, "/admin/sessions", Some(&cookie)).await).await;
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "a pin older than sessions.expire_after_seconds is not listed"
    );
    assert_eq!(sessions[0]["session_id"].as_str(), Some("s1"));
}

/// The day, week and lifetime totals read through the end of the current hour, so a request landed on the hour's
/// first millisecond counts while the clock still reads that millisecond.
#[tokio::test]
async fn a_request_on_the_hours_first_millisecond_counts_in_the_key_pool_and_account_totals() {
    use phoebis_ledger::{AttemptRecord, Record, RequestRecord};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#, Some(&cookie)).await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let key_generation = parts.store.api_key("desktop").unwrap().unwrap().created_at;
    let hour = (common::NOW / 3_600_000 + 1) * 3_600_000;
    common::step(
        &parts,
        std::time::Duration::from_millis((hour - common::NOW) as u64),
    );
    // The step outlasts the admin session's idle bound.
    let cookie = login(&parts.app, "admin-secret").await;
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "on-the-hour".into(),
            received_at: hour,
            finished_at: Some(hour),
            key_id: Some("desktop".into()),
            key_generation,
            pool_id: Some("main".into()),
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
            request_id: "on-the-hour".into(),
            attempt: 1,
            account_id: "direct".into(),
            account_kind: AccountKind::ApiKey,
            started_at: hour,
            outcome: "succeeded".into(),
            input_tokens: Some(100),
            output_tokens: Some(50),
            ..Default::default()
        }],
        bodies: None,
    });
    common::wait_json(&parts.app, "/admin/requests/on-the-hour", &cookie, |v| {
        v["request"]["id"] == "on-the-hour"
    })
    .await;
    let key = json(get(&parts.app, "/admin/keys", Some(&cookie)).await).await["keys"][0].clone();
    assert_eq!(
        (
            key["usage_7d"]["requests"].as_u64(),
            key["lifetime"]["requests"].as_u64()
        ),
        (Some(1), Some(1)),
        "{key}"
    );
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(pool["requests_24h"].as_u64(), Some(1), "{pool}");
    let accounts = json(get(&parts.app, "/admin/accounts", Some(&cookie)).await).await;
    let direct = accounts["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["id"] == "direct")
        .unwrap()
        .clone();
    assert_eq!(
        (
            direct["requests"]["last_24h"].as_u64(),
            direct["requests"]["last_7d"].as_u64(),
            direct["requests"]["lifetime"].as_u64()
        ),
        (Some(1), Some(1), Some(1)),
        "{direct}"
    );
}

#[tokio::test]
async fn keys_and_pools_carry_their_ledger_totals_status_and_traffic() {
    use phoebis_ledger::{AttemptRecord, Record, RequestRecord};
    // Sonnet 5 and Sonnet 4.5 at round figures of the case's own, since the ledger's test list prices neither.
    let prices = phoebis_ledger::PriceRevisions::from_yaml(
        "revisions:\n  - effective: 2026-01-01\n    models:\n      \
         claude-sonnet-5: {input: 1, cache_write_5m: 1.25, cache_write_1h: 2, cache_read: 0.1, output: 10}\n      \
         claude-sonnet-4-5: {input: 2, cache_write_5m: 2.5, cache_write_1h: 4, cache_read: 0.2, output: 20}\n",
        "test",
    )
    .expect("the case's price list parses");
    let parts = common::admin_parts_full_priced(prices).await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#, Some(&cookie)).await;
    post(
        &parts.app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    // The key's generation is the stamp the store gave it, read back rather than assumed.
    let key_generation = parts.store.api_key("desktop").unwrap().unwrap().created_at;
    let land = |id: &str, at: i64| {
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                id: id.into(),
                received_at: at,
                finished_at: Some(at + 100),
                key_id: Some("desktop".into()),
                key_generation,
                pool_id: Some("main".into()),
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
                account_id: "direct".into(),
                account_kind: AccountKind::ApiKey,
                started_at: at,
                outcome: "succeeded".into(),
                input_tokens: Some(100),
                output_tokens: Some(50),
                ..Default::default()
            }],
            bodies: None,
        });
    };
    for (id, at) in [("r1", now - 60_000), ("r2", now - 2 * 86_400_000)] {
        land(id, at);
    }
    let keys = common::wait_json(&parts.app, "/admin/keys", &cookie, |v| {
        v["keys"][0]["lifetime"]["requests"].as_u64() == Some(2)
    })
    .await;
    let key = keys["keys"][0].clone();
    // A reader prices each row's counts at read time on the case's list: 100 input tokens of Sonnet 5 at $1 a million
    // and 50 output tokens at $10 are $0.0006 a row.
    let (r1, r2) = (0.0006, 0.0006);
    assert_eq!(
        (
            key["usage_7d"]["requests"].as_u64(),
            key["usage_7d"]["tokens"].as_u64()
        ),
        (Some(2), Some(300))
    );
    assert!((key["lifetime"]["cost_usd"].as_f64().unwrap() - (r1 + r2)).abs() < 1e-9);
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (
            pool["status"].as_str(),
            pool["requests_24h"].as_u64(),
            pool["active_pins"].as_u64()
        ),
        (Some("active"), Some(1), Some(0))
    );
    // Only r1 falls in the last 24 hours, since r2 is two days old.
    assert!((pool["cost_24h"].as_f64().unwrap() - r1).abs() < 1e-9);
    let hour = phoebis_ledger::hour_of(now);
    let requests = |traffic: &[serde_json::Value]| {
        traffic
            .iter()
            .map(|b| b["requests"].as_u64().unwrap())
            .sum::<u64>()
    };
    let traffic = pool["traffic_24h"].as_array().unwrap();
    assert_eq!(
        (traffic.len(), traffic[0]["at"].as_i64()),
        (25, Some((hour - 24 * 3_600) * 1_000)),
        "the series starts where the day total does and ends with the current partial hour"
    );
    assert_eq!(Some(requests(traffic)), pool["requests_24h"].as_u64());
    // Older than 24 hours, yet inside the hour a day back that the day total counts from.
    land("r3", (hour - 24 * 3_600) * 1_000 + 60_000);
    let pools = common::wait_json(&parts.app, "/admin/pools", &cookie, |v| {
        v["pools"][0]["requests_24h"].as_u64() == Some(2)
    })
    .await;
    let traffic = pools["pools"][0]["traffic_24h"].as_array().unwrap();
    assert_eq!(
        (requests(traffic), traffic[0]["requests"].as_u64()),
        (2, Some(1)),
        "the card's head figure equals its bars"
    );
    // A plan request on the subscription account beside the api_key rows, on Sonnet 4.5, which the shipped cost
    // model has no weight for: the dollars count it and the billed part does not.
    let plan_at = now - 30_000;
    let usage = phoebis_routing::PinUsage {
        input: 100,
        output: 50,
        ..phoebis_routing::PinUsage::default()
    };
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "p1".into(),
            received_at: plan_at,
            finished_at: Some(plan_at + 100),
            key_id: Some("desktop".into()),
            key_generation,
            pool_id: Some("main".into()),
            model: "claude-sonnet-4-5".into(),
            canonical_model: "claude-sonnet-4-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "p1".into(),
            attempt: 1,
            account_id: "business".into(),
            account_kind: AccountKind::Oauth,
            started_at: plan_at,
            outcome: "succeeded".into(),
            input_tokens: Some(usage.input),
            output_tokens: Some(usage.output),
            ..Default::default()
        }],
        bodies: None,
    });
    // Sonnet 4.5's $2 and $20 a million tokens make $0.0012.
    let plan_usd = 0.0012;
    let close = |got: &serde_json::Value, want: f64| {
        got.as_f64()
            .is_some_and(|got| (got - want).abs() <= 1e-12 + want.abs() * 1e-9)
    };
    let keys = common::wait_json(&parts.app, "/admin/keys", &cookie, |v| {
        v["keys"][0]["lifetime"]["requests"].as_u64() == Some(4)
    })
    .await;
    for member in ["usage_7d", "lifetime"] {
        let totals = &keys["keys"][0][member];
        let cost = totals["cost_usd"].as_f64().unwrap();
        assert!(
            close(&totals["billed_usd"], cost - plan_usd) && totals.get("estimated").is_none(),
            "{member}: the api_key rows' dollars as billed, below the plan request's beside them: {totals}"
        );
    }
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    let cost = pool["cost_24h"].as_f64().unwrap();
    assert!(
        close(&pool["billed_24h"], cost - plan_usd),
        "the pool's day: its billed dollars below its dollars: {pool}"
    );
    let board = json(get(&parts.app, "/admin/dashboard", Some(&cookie)).await).await;
    let cost = board["cost_24h"].as_f64().unwrap();
    assert!(
        close(&board["billed_24h"], cost - plan_usd),
        "the dashboard's day reads its billed dollars as the pool's does: {board}"
    );
    assert_eq!(
        post(
            &parts.app,
            "/admin/accounts/direct/pause",
            "",
            Some(&cookie)
        )
        .await
        .status(),
        204
    );
    assert_eq!(
        json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0]["status"],
        "exhausted",
        "every member paused"
    );
    assert_eq!(
        patch(
            &parts.app,
            "/admin/pools/main",
            r#"{"enabled":false}"#,
            Some(&cookie)
        )
        .await
        .status(),
        200
    );
    assert_eq!(
        json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0]["status"],
        "disabled"
    );
}

#[tokio::test]
async fn the_key_lifetime_walks_the_older_rows_once_an_hour_and_a_key_created_again_carries_none_of_them(
) {
    use phoebis_ledger::{AttemptRecord, Record, RequestRecord};
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    let now = common::NOW;
    let pool = r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#;
    post(&parts.app, "/admin/pools", pool, Some(&cookie)).await;
    let key = r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#;
    post(&parts.app, "/admin/keys", key, Some(&cookie)).await;
    let key_generation = parts.store.api_key("desktop").unwrap().unwrap().created_at;
    let land = |id: &str, at: i64| {
        parts.ledger.record(Record::Request {
            request: RequestRecord {
                id: id.into(),
                received_at: at,
                finished_at: Some(at + 100),
                key_id: Some("desktop".into()),
                key_generation,
                pool_id: Some("main".into()),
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
                account_id: "direct".into(),
                account_kind: AccountKind::ApiKey,
                started_at: at,
                outcome: "succeeded".into(),
                input_tokens: Some(100),
                output_tokens: Some(50),
                ..Default::default()
            }],
            bodies: None,
        });
    };
    land("old", now - 30 * 24 * HOUR);
    land("new", now);
    common::landed(&parts, "old").await;
    // The key's create answered through the lifetime totals, which cached this hour's older part before "old" landed,
    // so the first poll reads an hour on. The step outlasts the admin session's idle bound.
    common::step(&parts, Duration::from_secs(3_600));
    let cookie = login(&parts.app, "admin-secret").await;
    let lifetime = |v: &serde_json::Value| v["keys"][0]["lifetime"]["requests"].as_u64();
    common::wait_json(&parts.app, "/admin/keys", &cookie, |v| {
        lifetime(v) == Some(2)
    })
    .await;
    let reads = || parts.db.debug_page_reads();
    let app = &parts.app;
    let poll =
        |cookie: String| async move { json(get(app, "/admin/keys", Some(&cookie)).await).await };
    let r = reads();
    poll(cookie.clone()).await;
    let warm = reads() - r;
    common::step(&parts, Duration::from_secs(3_600));
    let cookie = login(&parts.app, "admin-secret").await;
    let r = reads();
    poll(cookie.clone()).await;
    assert_eq!(
        reads() - r,
        warm + 1,
        "the first poll after the hour moved walks the older rows once more"
    );
    let r = reads();
    poll(cookie.clone()).await;
    assert_eq!(
        reads() - r,
        warm,
        "the second poll of the hour takes the older rows from the cache"
    );
    delete(&parts.app, "/admin/keys/desktop", Some(&cookie)).await;
    post(&parts.app, "/admin/keys", key, Some(&cookie)).await;
    assert_eq!(
        lifetime(&poll(cookie.clone()).await),
        Some(0),
        "a key created again under a deleted id carries none of the earlier holder's rows, since the cached older \
         rows are kept per generation and the live one is read out of them"
    );
}

/// The selector skips an account whose saved subscription end has passed, so the pool status does too: its only
/// such member reads subscription_ended, a word apart from a paused member's unavailable, and the pool exhausted.
#[tokio::test]
async fn a_member_past_its_saved_subscription_end_reads_subscription_ended_and_its_pool_exhausted()
{
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .set_state(
            "business",
            phoebis_store::AccountState::Ready,
            phoebis_store::StateCause::Operator,
        )
        .unwrap();
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","overage_policy":"allow","members":[{"account_id":"business","priority":0}]}"#, Some(&cookie)).await;
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (
            pool["status"].as_str(),
            pool["members"][0]["eligible"].as_str()
        ),
        (Some("active"), Some("eligible")),
        "a ready member before any end: {pool}"
    );
    assert_eq!(
        patch(
            &parts.app,
            "/admin/accounts/business",
            &format!(
                r#"{{"canceled":true,"subscription_ends_at":{}}}"#,
                common::NOW - 1
            ),
            Some(&cookie),
        )
        .await
        .status(),
        200
    );
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (
            pool["status"].as_str(),
            pool["members"][0]["eligible"].as_str()
        ),
        (Some("exhausted"), Some("subscription_ended")),
        "past its saved end the member is the selector's obstacle: {pool}"
    );
}

/// The selector passes over a usage-based seat whose spend reached its cap until the window resets, so the card reads
/// the member spent and a pool of that member alone exhausted.
#[tokio::test]
async fn a_seat_at_its_spend_cap_reads_spent_and_its_lone_pool_reads_exhausted() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .store
        .insert_account(&phoebis_store::AccountRow::for_tests(
            "seat",
            AccountKind::Oauth,
        ))
        .unwrap();
    parts
        .store
        .set_profile(
            "seat",
            r#"{"organization":{"rate_limit_tier":"default_claude_zero","seat_tier":"enterprise_usage_based"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_zero".into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"seat","priority":0}]}"#, Some(&cookie)).await;
    parts
        .router
        .report(phoebis_routing::Report::SpendHead {
            account_id: "seat".into(),
            utilization: Some(1.0),
            reset: Some(common::NOW + HOUR),
            observed_at: common::NOW,
            incarnation: 1,
        })
        .await;
    // A query queues behind the report, so the pool list reads the folded share.
    parts.router.spend_windows().await.unwrap();
    let pool = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (
            pool["status"].as_str(),
            pool["members"][0]["eligible"].as_str()
        ),
        (Some("exhausted"), Some("spent")),
        "a seat at its spend cap is the selector's obstacle: {pool}"
    );
}

#[tokio::test]
async fn a_pool_under_never_reads_exhausted_when_its_only_member_is_in_overage() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","overage_policy":"never","members":[{"account_id":"direct","priority":0}]}"#, Some(&cookie)).await;
    parts
        .router
        .report(phoebis_routing::Report::Overage {
            account_id: "direct".into(),
            evidence: phoebis_routing::OverageEvidence {
                in_use: true,
                since: Some(common::NOW),
                reset: None,
                observed_at: common::NOW,
                source: phoebis_routing::EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    let pools = common::wait_json(&parts.app, "/admin/pools", &cookie, |v| {
        v["pools"][0]["status"] == "exhausted"
    })
    .await;
    assert_eq!(pools["pools"][0]["members"][0]["eligible"], "overage");
    assert_eq!(
        patch(
            &parts.app,
            "/admin/pools/main",
            r#"{"overage_policy":"allow"}"#,
            Some(&cookie)
        )
        .await
        .status(),
        200
    );
    assert_eq!(
        json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"][0]["status"],
        "active",
        "the same overage is not an obstacle once the policy allows it"
    );
}

#[tokio::test]
async fn an_overage_whose_reset_has_passed_no_longer_marks_the_pool() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;
    post(&parts.app, "/admin/pools", r#"{"id":"main","label":"Main","strategy":"priority","overage_policy":"never","members":[{"account_id":"direct","priority":0}]}"#, Some(&cookie)).await;
    parts
        .router
        .report(phoebis_routing::Report::Overage {
            account_id: "direct".into(),
            evidence: phoebis_routing::OverageEvidence {
                in_use: true,
                since: Some(common::NOW - 3_600_000),
                reset: Some(common::NOW - 1),
                observed_at: common::NOW - 3_600_000,
                source: phoebis_routing::EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    // Synchronized on the account view, which reads the raw flag, before reading the pool, which converts it.
    common::wait_json(&parts.app, "/admin/accounts", &cookie, |v| {
        v["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == "direct" && a["overage"]["in_use"] == true)
    })
    .await;
    let pools = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await;
    assert_eq!(
        (
            pools["pools"][0]["status"].as_str(),
            pools["pools"][0]["members"][0]["eligible"].as_str()
        ),
        (Some("active"), Some("eligible")),
        "a reset that has passed no longer counts as overage evidence for eligibility"
    );
}

/// Every key admits Claude Code alone, so the answer carries no policy, and a body that still names one is
/// refused with the object sentence, as every unknown member of a key body is.
#[tokio::test]
async fn a_key_answers_no_client_policy_and_a_body_that_still_names_one_is_refused() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let named = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main","client_policy":"claude_code_only"}"#, // removed name
        Some(&cookie),
    )
    .await;
    let status = named.status().as_u16();
    assert_eq!(
        (status, json(named).await["error"].clone()),
        (400, serde_json::json!("body must be a JSON object")),
        "the create refuses the member the input no longer reads"
    );
    let created = json(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(created["id"].as_str(), Some("desktop"));
    let patched = patch(
        &app,
        "/admin/keys/desktop",
        r#"{"nickname":"bench"}"#,
        Some(&cookie),
    )
    .await;
    let status = patched.status().as_u16();
    assert_eq!(
        (status, json(patched).await["error"].clone()),
        (400, serde_json::json!("body must be a JSON object")),
        "the edit refuses the member the input no longer reads"
    );
}

#[tokio::test]
async fn a_pool_defaults_to_pace_with_the_kind_order_on_and_the_flag_is_the_operators_alone() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"dflt","label":"Default"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let body = json(created).await;
    assert_eq!(
        (
            body["strategy"].as_str(),
            body["prefer_subscription"].as_bool()
        ),
        (Some("pace"), Some(true)),
        "a fresh pool starts on pace with the kind order already on"
    );
    let off = json(
        patch(
            &app,
            "/admin/pools/dflt",
            r#"{"prefer_subscription":false}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(off["prefer_subscription"].as_bool(), Some(false));
    let edited = json(
        patch(
            &app,
            "/admin/pools/dflt",
            r#"{"strategy":"round_robin"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            edited["strategy"].as_str(),
            edited["prefer_subscription"].as_bool()
        ),
        (Some("round_robin"), Some(false)),
        "the strategy patch leaves the operator's flag standing"
    );
    assert_eq!(
        post(&app, "/admin/pools", r#"{"id":"nolabel"}"#, Some(&cookie))
            .await
            .status(),
        400
    );
}

#[tokio::test]
async fn a_pool_body_naming_a_removed_or_renamed_field_is_refused_as_an_unknown_field() {
    let (app, _up) = common::admin_app().await;
    let app = &app;
    let cookie = &login(app, "admin-secret").await;
    let created = post(
        app,
        "/admin/pools",
        r#"{"id":"eng","label":"Engine"}"#,
        Some(cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let listed =
        || async move { json(get(app, "/admin/pools", Some(cookie)).await).await["pools"].clone() };
    let before = listed().await;
    // The burn average's name before the rename, with a value the field took.
    let refused = post(
        app,
        "/admin/pools",
        r#"{"id":"old","label":"Old","burn_window_seconds":600}"#,
        Some(cookie),
    )
    .await;
    assert_eq!(refused.status(), 400, "POST");
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("body must be a JSON object"),
        "POST"
    );
    let refused = patch(
        app,
        "/admin/pools/eng",
        r#"{"burn_window_seconds":600}"#,
        Some(cookie),
    )
    .await;
    assert_eq!(refused.status(), 400, "PATCH");
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("body must be a JSON object"),
        "PATCH"
    );
    assert_eq!(listed().await, before, "a refused body writes nothing");
}

#[tokio::test]
async fn a_pool_refuses_an_unknown_strategy_name_and_an_unknown_field() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let refused = post(
        &app,
        "/admin/pools",
        r#"{"id":"legacy","label":"x","strategy":"foo"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"].as_str(),
        Some("strategy must be pace, priority, or round_robin")
    );
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main2","label":"Main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(
        patch(
            &app,
            "/admin/pools/main2",
            r#"{"unknown_field":1}"#,
            Some(&cookie),
        )
        .await
        .status(),
        400,
        "an unknown field is refused"
    );
}

#[tokio::test]
async fn a_pool_takes_protect_fable_allowance_and_refuses_another_word() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let patched = patch(
        &app,
        "/admin/pools/main",
        r#"{"protect_fable_allowance":"refuse"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(patched.status(), 200);
    assert_eq!(
        json(patched).await["protect_fable_allowance"],
        "refuse",
        "the pool answers the word it took"
    );
    let refused = patch(
        &app,
        "/admin/pools/main",
        r#"{"protect_fable_allowance":"sometimes"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    assert_eq!(
        json(refused).await["error"],
        "protect_fable_allowance must be off, refuse, or steer"
    );
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    assert_eq!(
        listed["pools"][0]["protect_fable_allowance"], "refuse",
        "the refused word left the stored one: {listed}"
    );
}

#[tokio::test]
async fn a_round_robin_pool_created_with_prefer_subscription_answers_the_flag() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let flags = |v: &serde_json::Value| {
        (
            v["strategy"].as_str().map(str::to_owned),
            v["prefer_subscription"].as_bool(),
        )
    };
    let preferred = post(&app, "/admin/pools", r#"{"id":"rotating","label":"Rotating","strategy":"round_robin","prefer_subscription":true,"members":[{"account_id":"direct","priority":0},{"account_id":"business","priority":1}]}"#, Some(&cookie)).await;
    assert_eq!(preferred.status(), 201);
    let rr = Some("round_robin".to_owned());
    assert_eq!(
        flags(&json(preferred).await),
        (rr.clone(), Some(true)),
        "the operator's flag is answered as stored"
    );
    let plain = post(
        &app,
        "/admin/pools",
        r#"{"id":"plain","label":"Plain","strategy":"round_robin","prefer_subscription":false}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        flags(&json(plain).await),
        (rr.clone(), Some(false)),
        "the flag is explicit either way"
    );
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    let stored = listed["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "rotating")
        .cloned()
        .unwrap();
    assert_eq!(
        flags(&stored),
        (rr, Some(true)),
        "the create stored the flag rather than answering it once"
    );
}

#[tokio::test]
async fn a_pool_carries_a_cache_ttl_policy_and_its_diagnostics_switch() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = json(post(&app, "/admin/pools", r#"{"id":"cached","label":"Cached","cache_ttl":{"enabled":true,"plan":{"main":"1h","subagent":"5m","models":[{"model":"claude-haiku-4-5-20251001","main":"5m","subagent":"5m"}]},"metered":{"main":"5m"}},"cache_diagnostics":true}"#, Some(&cookie)).await).await;
    assert_eq!(
        created["cache_ttl"]["plan"]["models"][0]["model"],
        "claude-haiku-4-5-20251001"
    );
    assert_eq!(created["cache_diagnostics"], true);
    let patched = json(
        patch(
            &app,
            "/admin/pools/cached",
            r#"{"cache_ttl":{"plan":{"subagent":"1h"}}}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            patched["cache_ttl"]["plan"]["subagent"].as_str(),
            patched["cache_ttl"]["metered"]["main"].as_str(),
            patched["cache_diagnostics"].as_bool()
        ),
        (Some("1h"), Some("5m"), Some(true)),
        "a partial policy merges over the stored one, one set at a time, and an omitted switch keeps its state"
    );
    let repatched = json(
        patch(
            &app,
            "/admin/pools/cached",
            r#"{"cache_ttl":{"metered":{"models":[{"model":"Claude-Sonnet-4-5[1m]","main":"5m","subagent":"5m"}]}}}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            repatched["cache_ttl"]["metered"]["models"][0]["model"].as_str(),
            repatched["cache_ttl"]["metered"]["main"].as_str(),
            repatched["cache_ttl"]["plan"]["subagent"].as_str(),
        ),
        (Some("claude-sonnet-4-5"), Some("5m"), Some("1h")),
        "an undated id under metered.models reads back canonical, and the untouched fields of both sets merge one level deep"
    );
    for (body, message) in [
        (
            r#"{"cache_ttl":{"plan":{"main":"2h"}}}"#,
            "cache_ttl is not a policy object",
        ),
        (
            r#"{"cache_ttl":{"unknown_field":"5m"}}"#,
            "cache_ttl is not a policy object",
        ),
        (
            r#"{"cache_ttl":{"plan":{"models":[{"model":"","main":"5m","subagent":"5m"}]}}}"#,
            "cache_ttl.plan.models[].model must be a model id",
        ),
        (
            r#"{"cache_ttl":{"plan":{"models":[{"model":"m","main":"5m","subagent":"5m"},{"model":"m","main":"1h","subagent":"1h"}]}}}"#,
            "cache_ttl.plan.models lists m twice",
        ),
        (r#"{"cache_ttl":[]}"#, "cache_ttl is not a policy object"),
    ] {
        let resp = patch(&app, "/admin/pools/cached", body, Some(&cookie)).await;
        assert_eq!(resp.status(), 400, "{body}");
        assert!(
            json(resp).await["error"]
                .as_str()
                .unwrap()
                .starts_with(message),
            "{body}"
        );
    }
}

#[tokio::test]
async fn a_new_pool_starts_with_its_diagnostics_switch_off() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let plain = json(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"plain","label":"Plain"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            plain["cache_ttl"]["enabled"].as_bool(),
            plain["cache_ttl"]["plan"]["main"].as_str(),
            plain["cache_ttl"]["metered"]["main"].as_str(),
            plain["cache_diagnostics"].as_bool()
        ),
        (Some(false), Some("1h"), Some("5m"), Some(false)),
        "defaults are answered in full, and the switch starts off"
    );
}

#[tokio::test]
async fn a_null_diagnostics_switch_is_refused_and_the_stored_one_stands() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let refused = post(
        &app,
        "/admin/pools",
        r#"{"id":"unset","label":"Unset","cache_diagnostics":null}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400, "a create sending null is refused");
    assert_eq!(
        json(refused).await["error"],
        "cache_diagnostics must be true or false"
    );
    post(
        &app,
        "/admin/pools",
        r#"{"id":"cached","label":"Cached","cache_diagnostics":true}"#,
        Some(&cookie),
    )
    .await;
    let refused = patch(
        &app,
        "/admin/pools/cached",
        r#"{"cache_diagnostics":null}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400, "a patch sending null is refused");
    assert_eq!(
        json(refused).await["error"],
        "cache_diagnostics must be true or false"
    );
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    let ids_and_switches: Vec<_> = listed["pools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| (p["id"].as_str().unwrap(), p["cache_diagnostics"].as_bool()))
        .collect();
    assert_eq!(
        ids_and_switches,
        [("cached", Some(true))],
        "the refused create stored nothing and the refused patch left the switch on"
    );
}

#[tokio::test]
async fn a_pool_created_with_the_thinking_switch_on_keeps_the_cache_switch_off_and_refuses_a_null_patch(
) {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let switches = |pool: &serde_json::Value| {
        (
            pool["thinking_diagnostics"].as_bool(),
            pool["cache_diagnostics"].as_bool(),
        )
    };
    let created = json(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"thinking","label":"Thinking","thinking_diagnostics":true}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        switches(&created),
        (Some(true), Some(false)),
        "the create stored the thinking switch alone: {created}"
    );
    let refused = patch(
        &app,
        "/admin/pools/thinking",
        r#"{"thinking_diagnostics":null}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400, "a patch sending null is refused");
    assert_eq!(
        json(refused).await["error"],
        "thinking_diagnostics must be true or false"
    );
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    assert_eq!(
        listed["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (p["id"].as_str().unwrap(), switches(p)))
            .collect::<Vec<_>>(),
        [("thinking", (Some(true), Some(false)))],
        "the refused patch left the stored switches as they were"
    );
}

#[tokio::test]
async fn a_member_with_an_unknown_field_is_refused_rather_than_silently_dropped() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#,
        Some(&cookie),
    )
    .await;
    let refused = patch(
        &app,
        "/admin/pools/main",
        r#"{"members":[{"account_id":"business","priority":0,"budgetMonthlyUsd":50.0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        refused.status(),
        400,
        "a misspelt budget key must not silently clear the member's budget"
    );
}

#[tokio::test]
async fn a_key_created_again_under_a_used_id_answers_the_stamped_generation() {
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
    let (app, _up, store, _router) = common::admin_parts_on(store).await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let first = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(first.status(), 201);
    assert_eq!(
        delete(&app, "/admin/keys/desktop", Some(&cookie))
            .await
            .status(),
        204
    );
    // The first holder's create is moved a minute past the store's clock: the state the second create sees when
    // it lands inside the first's millisecond, pinned rather than raced for.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE registry_changes SET at = at + 60000 WHERE target = 'desktop' AND kind = 'key_created'",
        [],
    )
    .unwrap();
    let previous: i64 = conn
        .query_row(
            "SELECT MAX(at) FROM registry_changes WHERE target = 'desktop' AND kind = 'key_created'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    let second = json(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            second["created_at"].as_i64(),
            store.api_key("desktop").unwrap().unwrap().created_at
        ),
        (Some(previous + 1), previous + 1),
        "the answer carries the generation the store stamped, not the route's clock"
    );
}

#[tokio::test]
async fn a_pool_patch_carrying_members_applies_both_or_refuses_before_the_policy_lands() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":1}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let refused = patch(
        &app,
        "/admin/pools/main",
        r#"{"affinity_ttl_seconds":120,"members":[{"account_id":"business","priority":0},{"account_id":"ghost","priority":1}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 404);
    assert_eq!(json(refused).await["error"], "account ghost not found");
    let kept = json(get(&app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (
            kept["affinity_ttl_seconds"].as_u64(),
            kept["members"].as_array().map(Vec::len),
            kept["members"][0]["account_id"].as_str()
        ),
        (Some(3600), Some(1), Some("direct")),
        "a member list naming an unknown account refuses before the policy is written"
    );
    let both = patch(
        &app,
        "/admin/pools/main",
        r#"{"affinity_ttl_seconds":120,"members":[{"account_id":"business","priority":0},{"account_id":"direct","priority":2}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(both.status(), 200);
    let body = json(both).await;
    let members: Vec<(&str, u64)> = body["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["account_id"].as_str().unwrap(),
                m["priority"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        (body["affinity_ttl_seconds"].as_u64(), members),
        (Some(120), vec![("business", 0), ("direct", 2)]),
        "one PATCH changes the policy and the members together"
    );
    let reread = json(get(&app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (&reread["affinity_ttl_seconds"], &reread["members"]),
        (&body["affinity_ttl_seconds"], &body["members"])
    );
}

#[tokio::test]
async fn a_pool_accepts_the_shedding_and_failover_fields_and_refuses_each_out_of_range_value() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let created = json(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"eng","label":"Engine","shed_cap":0.3,"burn_average_seconds":600,
                "shed_dwell_seconds":300,"five_hour_ceiling":0.8,"five_hour_shedding":false,
                "migrate_when_spent":false,"warm_sessions":"always","retry_in_place_seconds":5,
                "in_flight_cap":4,"overage_move_grace_minutes":10,"wind_down_minutes":15,
                "slow_down":true,"slow_down_stretch_seconds":600,"slow_down_hold_seconds":30,
                "return_to_plan":"when_cold","return_to_plan_dwell_seconds":0}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            created["shed_cap"].as_f64(),
            created["burn_average_seconds"].as_u64(),
            created["shed_dwell_seconds"].as_u64(),
            created["five_hour_ceiling"].as_f64(),
            created["five_hour_shedding"].as_bool(),
            created["migrate_when_spent"].as_bool(),
            created["warm_sessions"].as_str(),
            created["retry_in_place_seconds"].as_u64(),
            created["in_flight_cap"].as_u64(),
            created["overage_move_grace_minutes"].as_u64(),
            created["wind_down_minutes"].as_u64(),
        ),
        (
            Some(0.3),
            Some(600),
            Some(300),
            Some(0.8),
            Some(false),
            Some(false),
            Some("always"),
            Some(5),
            Some(4),
            Some(10),
            Some(15),
        ),
        "every shedding and failover field is answered as stored"
    );
    assert_eq!(
        (
            created["slow_down"].as_bool(),
            created["slow_down_stretch_seconds"].as_u64(),
            created["slow_down_hold_seconds"].as_u64(),
            created["return_to_plan"].as_str(),
            created["return_to_plan_dwell_seconds"].as_u64(),
        ),
        (Some(true), Some(600), Some(30), Some("when_cold"), Some(0)),
        "every slow-down and return-to-plan field is answered as stored"
    );
    assert!(
        created["moves_per_hour"].is_object(),
        "the pool card's figure is always an object, empty when nothing moved"
    );
    let switched = json(
        patch(
            &app,
            "/admin/pools/eng",
            r#"{"five_hour_shedding":true}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(switched["five_hour_shedding"].as_bool(), Some(true));
    for (body, message) in [
        (r#"{"shed_cap":0.09}"#, "shed_cap is between 0.1 and 1.0"),
        (r#"{"shed_cap":1.01}"#, "shed_cap is between 0.1 and 1.0"),
        (
            r#"{"burn_average_seconds":599}"#,
            "burn_average_seconds is between 600 and 7200",
        ),
        (
            r#"{"burn_average_seconds":7201}"#,
            "burn_average_seconds is between 600 and 7200",
        ),
        (
            r#"{"shed_dwell_seconds":299}"#,
            "shed_dwell_seconds is between 300 and 7200",
        ),
        (
            r#"{"shed_dwell_seconds":7201}"#,
            "shed_dwell_seconds is between 300 and 7200",
        ),
        (
            r#"{"five_hour_ceiling":0.49}"#,
            "five_hour_ceiling is between 0.5 and 1.0",
        ),
        (
            r#"{"five_hour_ceiling":1.01}"#,
            "five_hour_ceiling is between 0.5 and 1.0",
        ),
        (
            r#"{"warm_sessions":"sometimes"}"#,
            "warm_sessions must be always, never, or when_needed",
        ),
        (
            r#"{"slow_down_stretch_seconds":59}"#,
            "slow_down_stretch_seconds is between 60 and 18000",
        ),
        (
            r#"{"slow_down_stretch_seconds":18001}"#,
            "slow_down_stretch_seconds is between 60 and 18000",
        ),
        (
            r#"{"slow_down_hold_seconds":0}"#,
            "slow_down_hold_seconds is between 1 and 300",
        ),
        (
            r#"{"slow_down_hold_seconds":301}"#,
            "slow_down_hold_seconds is between 1 and 300",
        ),
        (
            r#"{"retry_in_place_seconds":301}"#,
            "retry_in_place_seconds is 0 to 300",
        ),
        (r#"{"in_flight_cap":0}"#, "in_flight_cap is at least 1"),
        (
            r#"{"overage_move_grace_minutes":301}"#,
            "overage_move_grace_minutes is 0 to 300",
        ),
        (
            r#"{"wind_down_minutes":10081}"#,
            "wind_down_minutes is at most 10080 (one week)",
        ),
        (
            r#"{"return_to_plan":"sometimes"}"#,
            "return_to_plan must be always, when_cold, or never",
        ),
        (
            r#"{"return_to_plan_dwell_seconds":86401}"#,
            "return_to_plan_dwell_seconds is between 0 and 86400",
        ),
        // The toggles take no bound: a value that is not a boolean fails the body's parse. The switch's stored name
        // fails it too, since the body takes `five_hour_shedding` under no alias.
        (r#"{"load_shedding":false}"#, "body must be a JSON object"),
        (
            r#"{"migrate_when_spent":"off"}"#,
            "body must be a JSON object",
        ),
        (r#"{"slow_down":"off"}"#, "body must be a JSON object"),
    ] {
        let refused = patch(&app, "/admin/pools/eng", body, Some(&cookie)).await;
        assert_eq!(refused.status(), 400, "{body}");
        assert_eq!(json(refused).await["error"].as_str(), Some(message));
    }
    // Every field's lower inclusive edge, accepted in one patch.
    let low = json(
        patch(
            &app,
            "/admin/pools/eng",
            r#"{"shed_cap":0.1,"burn_average_seconds":600,"shed_dwell_seconds":300,"five_hour_ceiling":0.5,
                "retry_in_place_seconds":0,"in_flight_cap":1,"overage_move_grace_minutes":0,
                "wind_down_minutes":0,"slow_down_stretch_seconds":60,"slow_down_hold_seconds":1,
                "return_to_plan_dwell_seconds":0}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            low["shed_cap"].as_f64(),
            low["burn_average_seconds"].as_u64(),
            low["shed_dwell_seconds"].as_u64(),
            low["five_hour_ceiling"].as_f64(),
            low["retry_in_place_seconds"].as_u64(),
            low["in_flight_cap"].as_u64(),
            low["overage_move_grace_minutes"].as_u64(),
            low["wind_down_minutes"].as_u64(),
            low["slow_down_stretch_seconds"].as_u64(),
            low["slow_down_hold_seconds"].as_u64(),
            low["return_to_plan_dwell_seconds"].as_u64(),
        ),
        (
            Some(0.1),
            Some(600),
            Some(300),
            Some(0.5),
            Some(0),
            Some(1),
            Some(0),
            Some(0),
            Some(60),
            Some(1),
            Some(0),
        ),
        "every field's lower inclusive edge is accepted"
    );
    // The fields with an upper edge, accepted in a second patch.
    let high = json(
        patch(
            &app,
            "/admin/pools/eng",
            r#"{"shed_cap":1,"burn_average_seconds":7200,"shed_dwell_seconds":7200,"five_hour_ceiling":1,
                "retry_in_place_seconds":300,"overage_move_grace_minutes":300,"wind_down_minutes":10080,
                "slow_down_stretch_seconds":18000,"slow_down_hold_seconds":300,
                "return_to_plan_dwell_seconds":86400}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            high["shed_cap"].as_f64(),
            high["burn_average_seconds"].as_u64(),
            high["shed_dwell_seconds"].as_u64(),
            high["five_hour_ceiling"].as_f64(),
            high["retry_in_place_seconds"].as_u64(),
            high["overage_move_grace_minutes"].as_u64(),
            high["wind_down_minutes"].as_u64(),
            high["slow_down_stretch_seconds"].as_u64(),
            high["slow_down_hold_seconds"].as_u64(),
            high["return_to_plan_dwell_seconds"].as_u64(),
        ),
        (
            Some(1.0),
            Some(7_200),
            Some(7_200),
            Some(1.0),
            Some(300),
            Some(300),
            Some(10_080),
            Some(18_000),
            Some(300),
            Some(86_400),
        ),
        "every field's upper inclusive edge is accepted"
    );
}

#[tokio::test]
async fn a_pool_accepts_its_affinity_fields_and_a_members_budget() {
    use common::{generation, wait_json};
    use phoebis_ledger::{AttemptRecord, Record, RequestRecord};

    let parts = common::admin_parts_full().await;
    let app = &parts.app;
    let cookie = login(app, "admin-secret").await;
    let created = json(
        post(
            app,
            "/admin/pools",
            r#"{"id":"main","label":"Main","strategy":"priority",
                "members":[{"account_id":"direct","priority":0,"budget_monthly_usd":50.0}]}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            created["affinity_mode"].as_str(),
            created["subagent_placement"].as_str(),
            created["session_placement"].as_str(),
            created["min_shared_prefix_tokens"].as_u64(),
            created["cache_ttl"]["inject_when_absent"].as_bool(),
        ),
        (
            Some("always"),
            Some("by_strategy"),
            Some("by_strategy"),
            Some(20_000),
            Some(false)
        ),
        "the four fields and the toggle default to the shipped preset"
    );
    assert_eq!(
        (
            created["members"][0]["budget_daily_usd"].as_f64(),
            created["members"][0]["budget_monthly_usd"].as_f64(),
            created["members"][0]["kind"].as_str(),
        ),
        (None, Some(50.0), Some("api_key")),
        "a member's budgets and its account's kind are answered"
    );
    post(
        app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let key_generation = generation(&parts.store, "desktop");
    // A real priced request against the budgeted member, so the writer's own refresh reports a real spend
    // over the ledger; the route's job is reading that report back, not computing it.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "r1".into(),
            received_at: common::NOW,
            key_id: Some("desktop".into()),
            key_generation,
            pool_id: Some("main".into()),
            session_id: Some("s1".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "r1".into(),
            attempt: 1,
            account_id: "direct".into(),
            account_kind: AccountKind::ApiKey,
            outcome: "succeeded".into(),
            input_tokens: Some(1_000),
            output_tokens: Some(100),
            ..Default::default()
        }],
        bodies: None,
    });
    let spent = wait_json(app, "/admin/pools", &cookie, |v| {
        v["pools"][0]["members"][0]["spends"][0]["spent_usd"]
            .as_f64()
            .is_some_and(|s| s > 0.0)
    })
    .await;
    let spends = &spent["pools"][0]["members"][0]["spends"];
    // The period ends at 2026-11-01T00:00:00Z, the first instant of the month after the rig's 2026-10-11.
    assert_eq!(
        (
            spends.as_array().map(Vec::len),
            spends[0]["period"].as_str(),
            spends[0]["period_end"].as_i64(),
        ),
        (Some(1), Some("month"), Some(1_793_491_200_000)),
        "one report for the one budget, its end the calendar month's own boundary at the fixture's clock"
    );
    let patched = json(
        patch(
            app,
            "/admin/pools/main",
            r#"{"affinity_mode":"when_cached","subagent_placement":"with_main","session_placement":"by_warm_prefix",
                "min_shared_prefix_tokens":5000,
                "members":[{"account_id":"direct","priority":0,"budget_daily_usd":10.0}]}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            patched["affinity_mode"].as_str(),
            patched["subagent_placement"].as_str(),
            patched["session_placement"].as_str(),
            patched["min_shared_prefix_tokens"].as_u64(),
            patched["members"][0]["budget_daily_usd"].as_f64(),
            patched["members"][0]["budget_monthly_usd"].as_f64(),
        ),
        (
            Some("when_cached"),
            Some("with_main"),
            Some("by_warm_prefix"),
            Some(5_000),
            Some(10.0),
            None
        ),
        "a patch round-trips the four fields and a member's budget"
    );
    for (body, message) in [
        (
            r#"{"affinity_mode":"sometimes"}"#,
            "affinity_mode must be always or when_cached",
        ),
        (
            r#"{"subagent_placement":"nowhere"}"#,
            "subagent_placement must be by_cohort, by_strategy, or with_main",
        ),
        (
            r#"{"session_placement":"nowhere"}"#,
            "session_placement must be by_strategy or by_warm_prefix",
        ),
        (
            r#"{"members":[{"account_id":"direct","priority":0,"budget_daily_usd":0}]}"#,
            "budget_daily_usd is above 0",
        ),
        (
            r#"{"members":[{"account_id":"direct","priority":0,"budget_monthly_usd":-5}]}"#,
            "budget_monthly_usd is above 0",
        ),
    ] {
        let refused = patch(app, "/admin/pools/main", body, Some(&cookie)).await;
        assert_eq!(refused.status(), 400, "{body}");
        assert_eq!(json(refused).await["error"].as_str(), Some(message));
    }
    let via_members = json(
        put(
            app,
            "/admin/pools/main/members",
            r#"{"members":[{"account_id":"direct","priority":0,"budget_monthly_usd":20.0}]}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            via_members["members"][0]["budget_daily_usd"].as_f64(),
            via_members["members"][0]["budget_monthly_usd"].as_f64(),
        ),
        (None, Some(20.0)),
        "PUT .../members carries a budget the same way a PATCH does"
    );
    let bad_budget = put(
        app,
        "/admin/pools/main/members",
        r#"{"members":[{"account_id":"direct","priority":0,"budget_daily_usd":-1}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(bad_budget.status(), 400);
    assert_eq!(
        json(bad_budget).await["error"].as_str(),
        Some("budget_daily_usd is above 0")
    );
    let cleared = json(
        put(
            app,
            "/admin/pools/main/members",
            r#"{"members":[{"account_id":"direct","priority":0}]}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            cleared["members"][0]["budget_daily_usd"].as_f64(),
            cleared["members"][0]["budget_monthly_usd"].as_f64(),
        ),
        (None, None),
        "a member list is a replacement, so an absent budget clears the stored one"
    );
}

#[tokio::test]
async fn a_member_carries_a_daily_and_a_monthly_budget_side_by_side() {
    use common::wait_json;

    let parts = common::admin_parts_full().await;
    let app = &parts.app;
    let cookie = login(app, "admin-secret").await;
    let created = post(
        app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority",
            "members":[{"account_id":"direct","priority":0,"budget_daily_usd":5.0,"budget_monthly_usd":50.0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    // Waits for the ledger's refresh to report both periods, so a member row that dropped one never settles and
    // one that doubled one fails the read below.
    let read = wait_json(app, "/admin/pools", &cookie, |v| {
        v["pools"][0]["members"][0]["spends"]
            .as_array()
            .is_some_and(|s| s.len() >= 2)
    })
    .await;
    let member = &read["pools"][0]["members"][0];
    assert_eq!(
        (
            member["budget_daily_usd"].as_f64(),
            member["budget_monthly_usd"].as_f64(),
        ),
        (Some(5.0), Some(50.0)),
        "both budgets are stored and answered side by side"
    );
    assert!(
        member["budget_until"].is_null(),
        "no budget is reached, so nothing holds the member: {member}"
    );
    let reports: Vec<(Option<&str>, Option<f64>)> = member["spends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["period"].as_str(), r["spent_usd"].as_f64()))
        .collect();
    assert_eq!(
        reports,
        [(Some("day"), Some(0.0)), (Some("month"), Some(0.0))],
        "one report per budgeted period, the day's before the month's, at no spend: {member}"
    );
}

#[tokio::test]
async fn a_budget_on_a_subscription_member_is_kept_and_a_null_budget_is_accepted() {
    let (app, _up) = common::admin_app_paired().await;
    let cookie = login(&app, "admin-secret").await;
    let member_of = |pools: &serde_json::Value, pool: &str, account: &str| {
        pools["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == pool)
            .and_then(|p| {
                p["members"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|m| m["account_id"] == account)
                    .cloned()
            })
            .unwrap()
    };
    let business = |pools: &serde_json::Value| member_of(pools, "main", "business");
    // At no spend the budget holds nothing back, so the verdict stays eligible and no report names a spend.
    let unspent = |member: &serde_json::Value| {
        member["eligible"].as_str() == Some("eligible")
            && member["budget_until"].is_null()
            && member["spends"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["spent_usd"].as_f64() == Some(0.0))
    };
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority",
            "members":[{"account_id":"business","priority":0,"budget_monthly_usd":50.0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        created.status(),
        201,
        "a subscription member's budget bounds its metered spend, so the create keeps it"
    );
    let member = business(&json(get(&app, "/admin/pools", Some(&cookie)).await).await);
    assert_eq!(
        (
            member["budget_daily_usd"].as_f64(),
            member["budget_monthly_usd"].as_f64(),
        ),
        (None, Some(50.0)),
        "{member}"
    );
    assert!(unspent(&member), "{member}");
    for (method, path, body, expected) in [
        (
            "PATCH",
            "/admin/pools/main",
            r#"{"members":[{"account_id":"business","priority":0,"budget_monthly_usd":10.0}]}"#,
            (None, Some(10.0)),
        ),
        (
            "PUT",
            "/admin/pools/main/members",
            r#"{"members":[{"account_id":"business","priority":0,"budget_daily_usd":10.0}]}"#,
            (Some(10.0), None),
        ),
    ] {
        let kept = if method == "PATCH" {
            patch(&app, path, body, Some(&cookie)).await
        } else {
            put(&app, path, body, Some(&cookie)).await
        };
        assert_eq!(kept.status(), 200, "{method} {path}");
        let member = business(&json(get(&app, "/admin/pools", Some(&cookie)).await).await);
        assert_eq!(
            (
                member["budget_daily_usd"].as_f64(),
                member["budget_monthly_usd"].as_f64(),
            ),
            expected,
            "{method} {path} keeps the subscription member's budget: {member}"
        );
        assert!(unspent(&member), "{method} {path}: {member}");
    }
    // An account belongs to one pool, so main lets business go before aux takes it.
    assert_eq!(
        put(
            &app,
            "/admin/pools/main/members",
            r#"{"members":[]}"#,
            Some(&cookie)
        )
        .await
        .status(),
        200
    );
    let accepted = post(
        &app,
        "/admin/pools",
        r#"{"id":"aux","label":"Aux","strategy":"priority",
            "members":[{"account_id":"business","priority":0,"budget_monthly_usd":null},
                       {"account_id":"direct","priority":1,"budget_monthly_usd":5.0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        accepted.status(),
        201,
        "a null budget on the OAuth member and a budget on the API-key member are accepted"
    );
    let pools = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    let budgets = |account: &str| {
        let member = member_of(&pools, "aux", account);
        (
            member["budget_daily_usd"].as_f64(),
            member["budget_monthly_usd"].as_f64(),
        )
    };
    assert_eq!(
        (budgets("business"), budgets("direct")),
        ((None, None), (None, Some(5.0))),
        "the aux pool stores no budget on the subscription member and 5.0 on the API-key member: {pools}"
    );
}

#[tokio::test]
async fn a_member_at_its_budget_reads_ineligible_and_its_lone_pool_reads_exhausted() {
    use common::{generation, wait_json};
    use phoebis_ledger::{AttemptRecord, Record, RequestRecord};

    let parts = common::admin_parts_full().await;
    let app = &parts.app;
    let cookie = login(app, "admin-secret").await;
    post(
        app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority",
            "members":[{"account_id":"direct","priority":0,"budget_monthly_usd":0.0001}]}"#,
        Some(&cookie),
    )
    .await;
    post(
        app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    let key_generation = generation(&parts.store, "desktop");
    // A tiny real budget against a normally priced attempt, so the spend reaches it without a contrived cost.
    parts.ledger.record(Record::Request {
        request: RequestRecord {
            id: "r1".into(),
            received_at: common::NOW,
            key_id: Some("desktop".into()),
            key_generation,
            pool_id: Some("main".into()),
            session_id: Some("s1".into()),
            model: "claude-sonnet-5".into(),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            origin: "client".into(),
            outcome: "succeeded".into(),
            attempts: 1,
            ..Default::default()
        },
        attempts: vec![AttemptRecord {
            request_id: "r1".into(),
            attempt: 1,
            account_id: "direct".into(),
            account_kind: AccountKind::ApiKey,
            outcome: "succeeded".into(),
            input_tokens: Some(1_000),
            output_tokens: Some(100),
            ..Default::default()
        }],
        bodies: None,
    });
    let spent = wait_json(app, "/admin/pools", &cookie, |v| {
        v["pools"][0]["members"][0]["eligible"] == "budget"
    })
    .await;
    assert_eq!(
        (
            spent["pools"][0]["members"][0]["eligible"].as_str(),
            spent["pools"][0]["status"].as_str(),
        ),
        (Some("budget"), Some("exhausted")),
        "a member whose spend reached its budget is ineligible, and its only pool reads exhausted"
    );
    // 2026-11-01T00:00:00Z, the first instant of the month after the rig's 2026-10-11.
    assert_eq!(
        spent["pools"][0]["members"][0]["budget_until"].as_i64(),
        Some(1_793_491_200_000),
        "the member is held to the end of the month whose budget it reached"
    );
    // Also in overage, under a policy that would otherwise read it as the obstacle: the selector checks
    // budget first, and this route must answer the same obstacle it would.
    patch(
        app,
        "/admin/pools/main",
        r#"{"overage_policy":"never"}"#,
        Some(&cookie),
    )
    .await;
    parts
        .router
        .report(phoebis_routing::Report::Overage {
            account_id: "direct".into(),
            evidence: phoebis_routing::OverageEvidence {
                in_use: true,
                since: Some(common::NOW - 3_600_000),
                reset: Some(common::NOW + 3_600_000),
                observed_at: common::NOW,
                source: phoebis_routing::EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    let both = wait_json(app, "/admin/pools", &cookie, |v| {
        v["pools"][0]["overage_policy"] == "never"
    })
    .await;
    assert_eq!(
        both["pools"][0]["members"][0]["eligible"].as_str(),
        Some("budget"),
        "budget is checked ahead of overage, the same order the selector's obstacle uses"
    );
}

#[tokio::test]
async fn a_patch_leaves_an_absent_engine_field_at_its_stored_value() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"eng","label":"Engine","shed_cap":0.3,"burn_average_seconds":900,
            "shed_dwell_seconds":600,"five_hour_ceiling":0.9,"five_hour_shedding":false,
            "migrate_when_spent":false,"warm_sessions":"always","retry_in_place_seconds":5,
            "in_flight_cap":4,"overage_move_grace_minutes":10,"wind_down_minutes":15,
            "slow_down":true,"slow_down_stretch_seconds":900,"slow_down_hold_seconds":60,
            "return_to_plan":"never","return_to_plan_dwell_seconds":300}"#,
        Some(&cookie),
    )
    .await;
    let edited = json(
        patch(
            &app,
            "/admin/pools/eng",
            r#"{"label":"Renamed"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        (
            edited["label"].as_str(),
            edited["shed_cap"].as_f64(),
            edited["burn_average_seconds"].as_u64(),
            edited["shed_dwell_seconds"].as_u64(),
            edited["five_hour_ceiling"].as_f64(),
            edited["five_hour_shedding"].as_bool(),
            edited["migrate_when_spent"].as_bool(),
            edited["warm_sessions"].as_str(),
            edited["retry_in_place_seconds"].as_u64(),
            edited["in_flight_cap"].as_u64(),
            edited["overage_move_grace_minutes"].as_u64(),
            edited["wind_down_minutes"].as_u64(),
        ),
        (
            Some("Renamed"),
            Some(0.3),
            Some(900),
            Some(600),
            Some(0.9),
            Some(false),
            Some(false),
            Some("always"),
            Some(5),
            Some(4),
            Some(10),
            Some(15),
        ),
        "an unrelated patch leaves every engine field at what it was stored with"
    );
    assert_eq!(
        (
            edited["slow_down"].as_bool(),
            edited["slow_down_stretch_seconds"].as_u64(),
            edited["slow_down_hold_seconds"].as_u64(),
            edited["return_to_plan"].as_str(),
            edited["return_to_plan_dwell_seconds"].as_u64(),
        ),
        (Some(true), Some(900), Some(60), Some("never"), Some(300)),
        "and every slow-down and return-to-plan field"
    );
}

/// One warning as a pool answer carries it.
fn warning(code: &str, fields: &[&str], text: &str) -> serde_json::Value {
    serde_json::json!({ "code": code, "fields": fields, "text": text })
}

#[tokio::test]
async fn the_pool_answer_lists_each_warning_that_holds_and_none_that_does_not() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    // The cohort check reads the router's pins, which a router loads when it starts, so the pool, its key and the
    // pins come first and a second app over the store reads them.
    let created = post(
        &first,
        "/admin/pools",
        r#"{"id":"cohort","label":"Cohort","in_flight_cap":1}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let created = post(
        &first,
        "/admin/keys",
        r#"{"id":"k","label":"k","pool_id":"cohort"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    // Session s1 holds two agents over three pins, its main agent on two models, so its cohort is two agents.
    for (agent, model) in [
        ("main", "claude-opus-5"),
        ("main", "claude-sonnet-5"),
        ("sub-1", "claude-sonnet-5"),
    ] {
        store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: "k".into(),
                session_id: "s1".into(),
                agent_id: agent.into(),
                model: model.into(),
                account_id: "business".into(),
                epoch: 1,
                created_at: common::NOW - 10_000,
                last_used_at: common::NOW - 5,
                key_generation: common::generation(&store, "k"),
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
                lane: phoebis_routing::lane_key(model, "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: true,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let app = &app;
    let cookie = &login(app, "admin-secret").await;
    let listed = |id: &'static str| async move {
        json(get(app, "/admin/pools", Some(cookie)).await).await["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("{id} is listed"))["warnings"]
            .clone()
    };
    assert_eq!(
        listed("cohort").await,
        serde_json::json!([warning(
            "cap_under_cohort",
            &["in_flight_cap"],
            "The in-flight cap is under the largest live cohort of 2 agents, so subagents of one session wait for a \
             slot they share."
        )]),
        "the cap of one is under the session's two agents"
    );
    let cleared = json(
        patch(
            app,
            "/admin/pools/cohort",
            r#"{"in_flight_cap":2}"#,
            Some(cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        cleared["warnings"],
        serde_json::json!([]),
        "a cap at the cohort holds it"
    );

    for (id, body, clear, code, fields, text) in [
        (
            "quarter",
            r#""shed_cap":0.2"#,
            r#"{"shed_cap":0.25}"#,
            "cap_under_quarter",
            &["shed_cap"][..],
            "A shed cap under 25 percent removes at most a quarter of the burn per round, so a window far over the \
             ceiling needs several rounds and dwells to come under it.",
        ),
        (
            "low",
            r#""five_hour_ceiling":0.79"#,
            r#"{"five_hour_ceiling":0.8}"#,
            "five_hour_ceiling_low",
            &["five_hour_ceiling"][..],
            "A 5-hour ceiling under 80 percent moves sessions that would have finished the window warm.",
        ),
        (
            "wall",
            r#""five_hour_ceiling":1.0"#,
            r#"{"five_hour_ceiling":0.99}"#,
            "five_hour_ceiling_without_margin",
            &["five_hour_ceiling"][..],
            "A ceiling at 100 percent leaves no margin for a stale reading or a large turn, so a session can reach \
             the wall before the round or the gate reads it.",
        ),
        (
            "hold",
            r#""slow_down_hold_seconds":151"#,
            r#"{"slow_down_hold_seconds":150}"#,
            "hold_over_window",
            &["slow_down_hold_seconds"][..],
            "A hold over 150 seconds leaves under 30 seconds of the client's first-byte window for the upstream's \
             head, so a slowed request can time out at the client and be sent again.",
        ),
        (
            "return",
            r#""return_to_plan":"always","return_to_plan_dwell_seconds":0"#,
            r#"{"return_to_plan_dwell_seconds":1}"#,
            "return_at_once",
            &["return_to_plan_dwell_seconds"][..],
            "A return dwell of zero returns every warm session on its first request at the metered member, so the \
             member serves one turn per session and the move's rewrite is paid each time.",
        ),
        (
            "off",
            r#""five_hour_shedding":false"#,
            r#"{"five_hour_shedding":true}"#,
            "shedding_off",
            &["five_hour_shedding", "slow_down"][..],
            "With 5-hour shedding off no round marks sessions on a member whose 5-hour window would pass the \
             ceiling, so a session stays until its window is spent or its account refuses it.",
        ),
        (
            "stay",
            r#""migrate_when_spent":false"#,
            r#"{"migrate_when_spent":true}"#,
            "spent_moves_off",
            &["migrate_when_spent"][..],
            "With spent moves off a session stays on an account whose window is spent, or that stands at the \
             weekly ceiling or holds its 7-day room for Fable, until the upstream refuses it, so the destination \
             gate never runs for that move.",
        ),
        (
            "never",
            r#""warm_sessions":"never""#,
            r#"{"warm_sessions":"when_needed"}"#,
            "warm_never",
            &["warm_sessions"][..],
            "With warm sessions never a round stops after the cold sessions, so the excess is covered only while \
             cold sessions carry it.",
        ),
        (
            "weekly",
            r#""weekly_ceiling":0.79"#,
            r#"{"weekly_ceiling":0.8}"#,
            "weekly_ceiling_low",
            &["weekly_ceiling"][..],
            "A weekly ceiling under 80 percent leaves a fifth of every week unused.",
        ),
    ] {
        let created = post(
            app,
            "/admin/pools",
            &format!(r#"{{"id":"{id}","label":"{id}",{body}}}"#),
            Some(cookie),
        )
        .await;
        assert_eq!(created.status(), 201, "{id}");
        let expected = serde_json::json!([warning(code, fields, text)]);
        assert_eq!(
            json(created).await["warnings"],
            expected,
            "the create answers {code}"
        );
        assert_eq!(listed(id).await, expected, "the list answers {code}");
        let cleared = json(
            patch(
                app,
                &format!("/admin/pools/{id}"),
                clear,
                Some(cookie),
            )
            .await,
        )
        .await;
        assert_eq!(
            cleared["warnings"],
            serde_json::json!([]),
            "{clear} clears {code}"
        );
    }
    // With the slow-down on, a session over the ceiling is slowed toward the reset instead of staying until its window
    // is spent, so the shedding check holds only while both switches are off.
    let shedding_off = || {
        serde_json::json!([warning(
            "shedding_off",
            &["five_hour_shedding", "slow_down"],
            "With 5-hour shedding off no round marks sessions on a member whose 5-hour window would pass the \
             ceiling, so a session stays until its window is spent or its account refuses it."
        )])
    };
    let slowed = post(
        app,
        "/admin/pools",
        r#"{"id":"slowed","label":"slowed","five_hour_shedding":false,"slow_down":true}"#,
        Some(cookie),
    )
    .await;
    assert_eq!(slowed.status(), 201);
    assert_eq!(
        json(slowed).await["warnings"],
        serde_json::json!([]),
        "the slow-down on keeps shedding_off silent"
    );
    assert_eq!(listed("slowed").await, serde_json::json!([]));
    let unslowed = json(
        patch(
            app,
            "/admin/pools/slowed",
            r#"{"slow_down":false}"#,
            Some(cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        unslowed["warnings"],
        shedding_off(),
        "with both switches off the check holds again"
    );
    // The affinity check runs while the policy injects, which takes the policy on and its injection on: the affinity
    // at the longest of the four TTLs clears it, and with the affinity under it again, the injection turned off on a
    // policy that stays on clears it, as the policy turned off does.
    let affinity = || {
        serde_json::json!([warning(
            "affinity_under_cache_ttl",
            &["affinity_ttl_seconds", "cache_ttl"],
            "The session affinity ends before the cache TTL the pool injects, so a pin can expire while its cache is \
             warm and the next request can land cold elsewhere."
        )])
    };
    let created = post(
        app,
        "/admin/pools",
        r#"{"id":"affinity","label":"affinity","affinity_ttl_seconds":600,
            "cache_ttl":{"enabled":true,"inject_when_absent":true}}"#,
        Some(cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(json(created).await["warnings"], affinity());
    assert_eq!(listed("affinity").await, affinity());
    for (body, expected) in [
        (r#"{"affinity_ttl_seconds":3600}"#, serde_json::json!([])),
        (r#"{"affinity_ttl_seconds":600}"#, affinity()),
        (
            r#"{"cache_ttl":{"enabled":true,"inject_when_absent":false}}"#,
            serde_json::json!([]),
        ),
        (
            r#"{"cache_ttl":{"enabled":true,"inject_when_absent":true}}"#,
            affinity(),
        ),
        (r#"{"cache_ttl":{"enabled":false}}"#, serde_json::json!([])),
    ] {
        let patched = json(patch(app, "/admin/pools/affinity", body, Some(cookie)).await).await;
        assert_eq!(patched["warnings"], expected, "{body}");
    }
    let several = json(
        post(
            app,
            "/admin/pools",
            r#"{"id":"several","label":"Several","warm_sessions":"never","five_hour_shedding":false,"shed_cap":0.2}"#,
            Some(cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        several["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["code"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["cap_under_quarter", "shedding_off", "warm_never"],
        "the checks that hold, sorted by code"
    );
    let plain = json(
        post(
            app,
            "/admin/pools",
            r#"{"id":"plain","label":"Plain"}"#,
            Some(cookie),
        )
        .await,
    )
    .await;
    assert_eq!(
        plain["warnings"],
        serde_json::json!([]),
        "the defaults hold no warning"
    );
}

/// Each member counts the pins under the pool's keys on its own account, so the members' counts sum to the pool's.
#[tokio::test]
async fn each_pool_member_answers_the_pins_under_the_pools_keys_on_its_account() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    // An account is a member of one pool, so the spare pool holds none: its key's pin on `business` is the one a
    // count over the account alone would take.
    for (pool, key, members) in [
        (
            "main",
            "k",
            r#"[{"account_id":"business","priority":0},{"account_id":"direct","priority":1}]"#,
        ),
        ("spare", "other", "[]"),
    ] {
        let created = post(
            &first,
            "/admin/pools",
            &format!(
                r#"{{"id":"{pool}","label":"{pool}","strategy":"priority","members":{members}}}"#
            ),
            Some(&cookie),
        )
        .await;
        assert_eq!(created.status(), 201, "{}", json(created).await);
        // A pin belongs to the live key of its id, so the key exists before the pins do.
        let created = post(
            &first,
            "/admin/keys",
            &format!(r#"{{"id":"{key}","label":"{key}","pool_id":"{pool}"}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(created.status(), 201, "{}", json(created).await);
    }
    for (key, session, account) in [
        ("k", "s1", "business"),
        ("k", "s2", "business"),
        ("k", "s3", "direct"),
        ("other", "s4", "business"),
    ] {
        store
            .upsert_pin(&phoebis_store::PinRow {
                key_id: key.into(),
                session_id: session.into(),
                agent_id: "main".into(),
                model: "claude-sonnet-4-5".into(),
                account_id: account.into(),
                epoch: 1,
                created_at: common::NOW - 10_000,
                last_used_at: common::NOW - 5,
                key_generation: common::generation(&store, key),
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
                lane: phoebis_routing::lane_key("claude-sonnet-4-5", "standard", "none", "-"),
                entrypoint: None,
                mark: None,
                auxiliary_only: false,
                effort: None,
                ended: false,
                thinking_sums: Default::default(),
                bind: None,
                compacted: false,
                parent_agent_id: None,
                marker: true,
                keepalive_stopped: false,
            })
            .unwrap();
    }
    // A second app over the same store: its router task loads the pins the first one never saw.
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    let pools = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    let main = pools["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"] == "main")
        .expect("the main pool is listed");
    let members: Vec<(&str, Option<u64>)> = main["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| (m["account_id"].as_str().unwrap(), m["active_pins"].as_u64()))
        .collect();
    assert_eq!(
        (members, main["active_pins"].as_u64()),
        (vec![("business", Some(2)), ("direct", Some(1))], Some(3)),
        "the spare pool's pin on business counts for neither member: {main}"
    );
}

/// A pin of `claude-sonnet-4-5` on `business` under `key`, refreshed at its last use.
fn business_pin(
    store: &phoebis_store::Store,
    key: &str,
    session: &str,
    agent: &str,
    last_used_at: i64,
    auxiliary_only: bool,
) -> phoebis_store::PinRow {
    phoebis_store::PinRow {
        key_id: key.into(),
        session_id: session.into(),
        agent_id: agent.into(),
        model: "claude-sonnet-4-5".into(),
        account_id: "business".into(),
        epoch: 1,
        created_at: common::NOW - 10 * HOUR,
        last_used_at,
        key_generation: common::generation(store, key),
        incarnation: 1,
        burn: phoebis_store::PinBurn::default(),
        burn_at: None,
        burn_banded: phoebis_store::PinBurn::default(),
        burn_fast: phoebis_store::PinBurn::default(),
        burn_unmetered: phoebis_store::PinBurn::default(),
        burn_unmetered_model: None,
        last_input_tokens: 0,
        last_refresh_at: last_used_at,
        cache_ttl_ms: 300_000,
        shed: None,
        static_hash: None,
        tail_hash: None,
        lane: phoebis_routing::lane_key("claude-sonnet-4-5", "standard", "none", "-"),
        entrypoint: None,
        mark: None,
        auxiliary_only,
        effort: None,
        ended: false,
        thinking_sums: Default::default(),
        bind: None,
        compacted: false,
        parent_agent_id: None,
        marker: true,
        keepalive_stopped: false,
    }
}

/// The agent ids of the pins the pool's read answers, in its order.
async fn pinned_agents(app: &axum::Router, cookie: &str, pool: &str) -> Vec<String> {
    let read = get(app, &format!("/admin/pools/{pool}/pins"), Some(cookie)).await;
    assert_eq!(read.status(), 200);
    json(read).await["pins"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["agent_id"].as_str().unwrap().to_string())
        .collect()
}

/// A shedding round walks each pin under the pool's keys, so the read keeps the two pins the sessions list leaves out:
/// one only auxiliary requests used and one idle past the sessions timeout of one hour.
#[tokio::test]
async fn a_pools_pins_read_answers_the_pins_that_the_sessions_list_hides() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    // An affinity of a day keeps the idle pin in the router past the sessions timeout.
    let created = post(
        &first,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","affinity_ttl_seconds":86400}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201, "{}", json(created).await);
    let created = post(
        &first,
        "/admin/keys",
        r#"{"id":"k","label":"k","pool_id":"main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201, "{}", json(created).await);
    for pin in [
        business_pin(&store, "k", "s1", "auxiliary", common::NOW - 5, true),
        business_pin(&store, "k", "s2", "idle", common::NOW - 2 * HOUR, false),
    ] {
        store.upsert_pin(&pin).unwrap();
    }
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(
        pinned_agents(&app, &cookie, "main").await,
        ["auxiliary", "idle"]
    );
}

/// A pin under another pool's key is no pin of this pool's rounds, though it stands on a member of this pool.
#[tokio::test]
async fn a_pools_pins_read_leaves_out_a_pin_under_another_pools_key() {
    let (first, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&first, "admin-secret").await;
    // An account is a member of one pool, so `side` holds none: its key's pin on `business` is the pin an account keeps
    // under a pool it left until the pin ends.
    for (pool, key, members) in [
        ("main", "k", r#"[{"account_id":"business","priority":0}]"#),
        ("side", "k-side", "[]"),
    ] {
        let created = post(
            &first,
            "/admin/pools",
            &format!(
                r#"{{"id":"{pool}","label":"{pool}","strategy":"priority","members":{members}}}"#
            ),
            Some(&cookie),
        )
        .await;
        assert_eq!(created.status(), 201, "{}", json(created).await);
        let created = post(
            &first,
            "/admin/keys",
            &format!(r#"{{"id":"{key}","label":"{key}","pool_id":"{pool}"}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(created.status(), 201, "{}", json(created).await);
    }
    for pin in [
        business_pin(&store, "k", "s1", "main", common::NOW - 5, false),
        business_pin(&store, "k-side", "s2", "side", common::NOW - 5, false),
    ] {
        store.upsert_pin(&pin).unwrap();
    }
    let (app, _up2, _store, _router2) = common::admin_parts_on(store.clone()).await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(pinned_agents(&app, &cookie, "main").await, ["main"]);
}

/// An operator who reads an empty pool where the router is gone would take it for a pool with no pin.
#[tokio::test]
async fn a_pools_pins_read_refuses_once_the_router_is_gone() {
    let (app, _up, _store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201, "{}", json(created).await);
    router.shutdown().await.unwrap();
    let refused = get(&app, "/admin/pools/main/pins", Some(&cookie)).await;
    assert_eq!(refused.status(), 503);
}

/// Each read of a pool looks the pool up for itself, so this read's 404 is its own.
#[tokio::test]
async fn a_pools_pins_read_answers_404_for_a_pool_the_registry_does_not_hold() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let refused = get(&app, "/admin/pools/nope/pins", Some(&cookie)).await;
    assert_eq!(refused.status(), 404);
}

#[tokio::test]
async fn a_member_list_naming_an_account_twice_is_refused_before_any_write_on_post_put_and_patch() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let twice = r#"[{"account_id":"direct","priority":0},{"account_id":"business","priority":1},{"account_id":"direct","priority":2}]"#;
    let refused = post(
        &app,
        "/admin/pools",
        &format!(r#"{{"id":"dup","label":"Dup","strategy":"priority","members":{twice}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 409);
    assert_eq!(
        json(refused).await["error"],
        "members name account direct twice"
    );
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    assert!(
        listed["pools"].as_array().unwrap().is_empty(),
        "the refused create left no pool row: {listed}"
    );
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":1}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let before = json(get(&app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    let put_refused = put(
        &app,
        "/admin/pools/main/members",
        &format!(r#"{{"members":{twice}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(put_refused.status(), 409);
    assert_eq!(
        json(put_refused).await["error"],
        "members name account direct twice"
    );
    let patch_refused = patch(
        &app,
        "/admin/pools/main",
        &format!(r#"{{"label":"Renamed","affinity_ttl_seconds":120,"members":{twice}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(patch_refused.status(), 409);
    assert_eq!(
        json(patch_refused).await["error"],
        "members name account direct twice"
    );
    let unknown_twice = patch(
        &app,
        "/admin/pools/main",
        r#"{"members":[{"account_id":"ghost","priority":0},{"account_id":"ghost","priority":1}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            unknown_twice.status().as_u16(),
            json(unknown_twice).await["error"].clone()
        ),
        (409, serde_json::json!("members name account ghost twice")),
        "the repeat is refused before any member is looked up"
    );
    let after = json(get(&app, "/admin/pools", Some(&cookie)).await).await["pools"][0].clone();
    assert_eq!(
        (
            &after["label"],
            &after["affinity_ttl_seconds"],
            &after["members"],
            &after["updated_at"]
        ),
        (
            &before["label"],
            &before["affinity_ttl_seconds"],
            &before["members"],
            &before["updated_at"]
        ),
        "neither the members nor the policy moved"
    );
}

/// Pool `main` holding `direct` and pool `other` holding `business`, both created through the route.
async fn direct_in_main(app: &axum::Router, cookie: &str) {
    for body in [
        r#"{"id":"main","label":"Main","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#,
        r#"{"id":"other","label":"Other","strategy":"priority","members":[{"account_id":"business","priority":0}]}"#,
    ] {
        assert_eq!(
            post(app, "/admin/pools", body, Some(cookie)).await.status(),
            201
        );
    }
}

#[tokio::test]
async fn a_member_in_another_pool_is_refused_on_create_patch_and_put_naming_both() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    direct_in_main(&app, &cookie).await;
    let other = |listed: serde_json::Value| {
        listed["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "other")
            .unwrap()
            .clone()
    };
    let before = other(json(get(&app, "/admin/pools", Some(&cookie)).await).await);
    let refusal = (
        409,
        serde_json::json!("account direct is a member of pool main"),
    );
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"third","label":"Third","strategy":"priority","members":[{"account_id":"direct","priority":0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            created.status().as_u16(),
            json(created).await["error"].clone()
        ),
        refusal,
        "the create"
    );
    let patched = patch(
        &app,
        "/admin/pools/other",
        r#"{"label":"Renamed","members":[{"account_id":"business","priority":0},{"account_id":"direct","priority":1}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            patched.status().as_u16(),
            json(patched).await["error"].clone()
        ),
        refusal,
        "the edit"
    );
    let put_refused = put(
        &app,
        "/admin/pools/other/members",
        r#"{"members":[{"account_id":"direct","priority":0}]}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            put_refused.status().as_u16(),
            json(put_refused).await["error"].clone()
        ),
        refusal,
        "the member list's own route"
    );
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    assert!(
        listed["pools"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["id"] != "third"),
        "the refused create left no pool row: {listed}"
    );
    let after = other(listed);
    assert_eq!(
        (&after["label"], &after["members"], &after["updated_at"]),
        (&before["label"], &before["members"], &before["updated_at"]),
        "neither the members, the label nor the stamp moved"
    );
}

#[tokio::test]
async fn a_list_with_a_repeat_and_a_foreign_member_is_refused_for_the_repeat() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    direct_in_main(&app, &cookie).await;
    let members = r#"[{"account_id":"direct","priority":0},{"account_id":"business","priority":1},{"account_id":"business","priority":2}]"#;
    let refusal = (
        409,
        serde_json::json!("members name account business twice"),
    );
    let created = post(
        &app,
        "/admin/pools",
        &format!(r#"{{"id":"third","label":"Third","strategy":"priority","members":{members}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            created.status().as_u16(),
            json(created).await["error"].clone()
        ),
        refusal
    );
    let patched = patch(
        &app,
        "/admin/pools/other",
        &format!(r#"{{"members":{members}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            patched.status().as_u16(),
            json(patched).await["error"].clone()
        ),
        refusal
    );
    let put_refused = put(
        &app,
        "/admin/pools/other/members",
        &format!(r#"{{"members":{members}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            put_refused.status().as_u16(),
            json(put_refused).await["error"].clone()
        ),
        refusal
    );
}

#[tokio::test]
async fn the_members_route_names_a_missing_list_apart_from_a_body_that_is_no_object() {
    let (app, _up) = common::admin_app().await;
    let app = &app;
    let cookie = &login(app, "admin-secret").await;
    direct_in_main(app, cookie).await;
    let main = || async move {
        json(get(app, "/admin/pools", Some(cookie)).await).await["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"] == "main")
            .unwrap()
            .clone()
    };
    let before = main().await;
    let missing = "body must carry a members list";
    let no_object = "body must be a JSON object";
    let cases = [
        ("{}", missing),
        (r#"{"members":null}"#, missing),
        (r#"{"members":5}"#, missing),
        (r#"{"members":{}}"#, missing),
        ("[]", no_object),
        (
            r#"{"members":[{"account_id":"direct","weight":1}]}"#,
            no_object,
        ),
        (r#"{"members":[5]}"#, no_object),
        (r#"{"members":[],"members":[]}"#, no_object),
    ];
    let mut answers = Vec::new();
    for (body, _) in cases {
        let refused = put(app, "/admin/pools/main/members", body, Some(cookie)).await;
        let status = refused.status().as_u16();
        answers.push((body, status, json(refused).await["error"].clone()));
    }
    assert_eq!(
        answers,
        cases
            .map(|(body, sentence)| (body, 400, serde_json::json!(sentence)))
            .to_vec()
    );
    let after = main().await;
    assert_eq!(
        (&after["members"], &after["updated_at"]),
        (&before["members"], &before["updated_at"]),
        "no refused list landed"
    );
}

#[tokio::test]
async fn a_label_or_notes_past_256_bytes_is_refused_naming_the_field() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let long = "x".repeat(257);
    // 129 characters but 258 bytes: the bound counts bytes.
    let wide = "\u{e9}".repeat(129);
    // 128 characters, 256 bytes: at the bound, so admitted.
    let edge = "\u{e9}".repeat(128);
    let created = post(
        &app,
        "/admin/accounts",
        &format!(r#"{{"id":"long","kind":"oauth","label":"{long}"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            created.status().as_u16(),
            json(created).await["error"].clone()
        ),
        (400, serde_json::json!("label is at most 256 bytes"))
    );
    assert!(store.account("long").unwrap().is_none());
    let renamed = patch(
        &app,
        "/admin/accounts/business",
        &format!(r#"{{"label":"{wide}","enabled":false}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            renamed.status().as_u16(),
            json(renamed).await["error"].clone()
        ),
        (400, serde_json::json!("label is at most 256 bytes"))
    );
    let business = store.account("business").unwrap().unwrap();
    assert_eq!(
        (business.label.as_str(), business.enabled),
        ("Business", true),
        "the refused edit wrote nothing"
    );
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let key = post(
        &app,
        "/admin/keys",
        &format!(r#"{{"id":"desktop","label":"{long}","pool_id":"main"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (key.status().as_u16(), json(key).await["error"].clone()),
        (400, serde_json::json!("label is at most 256 bytes"))
    );
    assert!(store.api_key("desktop").unwrap().is_none());
    let key = post(
        &app,
        "/admin/keys",
        &format!(r#"{{"id":"desktop","label":"{edge}","notes":"{edge}","pool_id":"main"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(key.status(), 201, "256 bytes is within the bound");
    let notes = patch(
        &app,
        "/admin/keys/desktop",
        &format!(r#"{{"label":"Desktop","notes":"{long}"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (notes.status().as_u16(), json(notes).await["error"].clone()),
        (400, serde_json::json!("notes is at most 256 bytes"))
    );
    let stored = store.api_key("desktop").unwrap().unwrap();
    assert_eq!(
        (stored.label.as_str(), stored.notes.as_deref()),
        (edge.as_str(), Some(edge.as_str())),
        "the refused edit wrote nothing"
    );
}

#[tokio::test]
async fn a_pool_label_past_256_bytes_answers_400() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let long = "x".repeat(257);
    let edge = "x".repeat(256);
    let refused = post(
        &app,
        "/admin/pools",
        &format!(r#"{{"id":"main","label":"{long}"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 400);
    // The same id again: a refused create that had written its pool would answer this one `409`.
    let created = post(
        &app,
        "/admin/pools",
        &format!(r#"{{"id":"main","label":"{edge}"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201, "256 bytes is within the bound");
    let listed = json(get(&app, "/admin/pools", Some(&cookie)).await).await;
    assert_eq!(listed["pools"][0]["label"], edge.as_str());
}

#[tokio::test]
async fn listing_three_pools_reads_the_registry_once() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    // An account belongs to one pool, so the harness's two accounts go to the first two pools and the third holds
    // none.
    let create = |id: &'static str, members: &'static str| {
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            let body = format!(
                r#"{{"id":"{id}","label":"{id}","strategy":"priority","members":{members}}}"#
            );
            assert_eq!(
                post(&app, "/admin/pools", &body, Some(&cookie))
                    .await
                    .status(),
                201
            );
        }
    };
    // The fewest takes over three lists, so a background task that takes the store during one of them cannot
    // pass for a read the list made.
    let takes_per_list = || {
        let (app, cookie, store) = (app.clone(), cookie.clone(), store.clone());
        async move {
            let mut fewest = u64::MAX;
            for _ in 0..3 {
                let before = store.debug_lock_count();
                let listed = get(&app, "/admin/pools", Some(&cookie)).await;
                assert_eq!(listed.status(), 200);
                fewest = fewest.min(store.debug_lock_count() - before);
            }
            fewest
        }
    };
    create("one", r#"[{"account_id":"direct","priority":0}]"#).await;
    let one = takes_per_list().await;
    create("two", r#"[{"account_id":"business","priority":1}]"#).await;
    create("three", "[]").await;
    let three = takes_per_list().await;
    assert_eq!(
        three, one,
        "the list takes the store the same number of times for three pools as for one"
    );
}

/// Waits, within five seconds, for the edit spawned before it to park on its store hold.
async fn until_parked(parked: impl Fn() -> bool) {
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !parked() {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the first edit never reached its write"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

/// Waits, within five seconds, for the edit spawned before it to park on its store hold or to answer before it
/// reaches the store, so a route that refuses the edit itself shows its own answer rather than a timeout.
async fn until_parked_or_answered<T>(parked: impl Fn() -> bool, edit: &tokio::task::JoinHandle<T>) {
    let give_up = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !parked() && !edit.is_finished() {
        assert!(
            tokio::time::Instant::now() < give_up,
            "the edit neither reached its write nor answered"
        );
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}

// The parked edit blocks a thread of the blocking pool until the hold is released, and the workers serve the requests
// the case sends meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_pool_edits_from_one_read_answer_409_on_the_second() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"main","label":"Main","strategy":"priority"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let hold = store.debug_hold_next_pool_write();
    let first = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/pools/main",
                r#"{"label":"First"}"#,
                Some(&cookie),
            )
            .await
        }
    });
    until_parked(|| hold.is_parked()).await;
    let second = patch(
        &app,
        "/admin/pools/main",
        r#"{"label":"Second"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(second.status(), 200);
    hold.release();
    let first = first.await.unwrap();
    assert_eq!(first.status(), 409);
    assert_eq!(
        first.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        json(first).await["error"],
        "the pool changed while it was being edited, so reload and try again"
    );
    assert_eq!(
        store.pool("main").unwrap().unwrap().label,
        "Second",
        "the edit read before the other landed wrote nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_key_edits_from_one_read_answer_409_on_the_second() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let hold = store.debug_hold_next_key_write();
    let first = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/keys/desktop",
                r#"{"label":"First"}"#,
                Some(&cookie),
            )
            .await
        }
    });
    until_parked(|| hold.is_parked()).await;
    let second = patch(
        &app,
        "/admin/keys/desktop",
        r#"{"label":"Second"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(second.status(), 200);
    hold.release();
    let first = first.await.unwrap();
    assert_eq!(first.status(), 409);
    assert_eq!(
        first.headers().get("x-phoebis-error-code").unwrap(),
        "stale_edit"
    );
    assert_eq!(
        json(first).await["error"],
        "the key changed while it was being edited, so reload and try again"
    );
    assert_eq!(
        store.api_key("desktop").unwrap().unwrap().label,
        "Second",
        "the edit read before the other landed wrote nothing"
    );
}

/// The `revision` a console read the row at, from the list it reads the rows from.
async fn listed_revision(app: &axum::Router, cookie: &str, list: &str, id: &str) -> u64 {
    let rows = json(get(app, &format!("/admin/{list}"), Some(cookie)).await).await;
    rows[list]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .unwrap()["revision"]
        .as_u64()
        .unwrap()
}

/// A pool `main` and its key `desktop`, the rows the fenced edits below read and write.
async fn pool_and_key(app: &axum::Router, cookie: &str) {
    assert_eq!(
        post(
            app,
            "/admin/pools",
            r#"{"id":"main","label":"Main","strategy":"priority"}"#,
            Some(cookie),
        )
        .await
        .status(),
        201
    );
    assert_eq!(
        post(
            app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(cookie),
        )
        .await
        .status(),
        201
    );
}

#[tokio::test]
async fn a_pool_edit_with_a_stale_expected_revision_answers_409_and_writes_nothing() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let read = listed_revision(&app, &cookie, "pools", "main").await;
    // A stamp behind or ahead of the row's, the row's stamp under the next incarnation, and an incarnation past the
    // token's share: a view the row no longer matches, refused as stale rather than as a malformed token.
    for sent in [read - 1, read + 1, read + (1 << 42), i64::MAX as u64] {
        let stale = patch(
            &app,
            "/admin/pools/main",
            &format!(r#"{{"label":"Moved","expected_revision":{sent}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(stale.status(), 409, "{sent}");
        assert_eq!(
            stale.headers().get("x-phoebis-error-code").unwrap(),
            "stale_edit",
            "{sent}"
        );
        assert_eq!(
            json(stale).await["error"],
            "the pool changed while it was being edited, so reload and try again",
            "{sent}"
        );
    }
    assert_eq!(store.pool("main").unwrap().unwrap().label, "Main");
}

// The parked edit blocks a thread of the blocking pool until the hold is released, and the workers serve the requests
// the case sends meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_pool_edit_answers_404_when_the_pool_is_deleted_while_it_is_saved() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    // A pool with keys refuses the delete (`PoolInUse`), so with none the delete lands under the parked edit.
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"main","label":"Main","strategy":"priority"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let stale = listed_revision(&app, &cookie, "pools", "main").await - 1;
    let hold = store.debug_hold_next_pool_write();
    let edit = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/pools/main",
                &format!(r#"{{"label":"Moved","expected_revision":{stale}}}"#),
                Some(&cookie),
            )
            .await
        }
    });
    until_parked_or_answered(|| hold.is_parked(), &edit).await;
    assert_eq!(
        delete(&app, "/admin/pools/main", Some(&cookie))
            .await
            .status(),
        204
    );
    hold.release();
    let answered = edit.await.unwrap();
    assert_eq!(answered.status(), 404);
    assert_eq!(json(answered).await["error"], "pool not found");
}

#[tokio::test]
async fn a_pool_edit_with_the_fresh_stamp_lands_and_the_stamp_moves() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let read = listed_revision(&app, &cookie, "pools", "main").await;
    let body = format!(r#"{{"label":"Moved","expected_revision":{read}}}"#);
    let fresh = patch(&app, "/admin/pools/main", &body, Some(&cookie)).await;
    assert_eq!(fresh.status(), 200);
    assert!(json(fresh).await["revision"].as_u64().unwrap() > read);
    assert_eq!(store.pool("main").unwrap().unwrap().label, "Moved");
    let again = patch(&app, "/admin/pools/main", &body, Some(&cookie)).await;
    assert_eq!(
        again.status(),
        409,
        "the write moved the stamp the body still names"
    );
}

#[tokio::test]
async fn a_malformed_expected_revision_answers_400_and_writes_nothing() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    for value in ["null", r#""later""#, "1.5", "-1"] {
        let refused = patch(
            &app,
            "/admin/pools/main",
            &format!(r#"{{"label":"Moved","expected_revision":{value}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(refused.status(), 400, "{value}");
        assert_eq!(
            json(refused).await["error"],
            "expected_revision is the revision the row was read at",
            "{value}"
        );
        assert_eq!(
            store.pool("main").unwrap().unwrap().label,
            "Main",
            "{value}"
        );
    }
}

#[tokio::test]
async fn a_key_edit_with_a_stale_expected_revision_answers_409_and_writes_nothing() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let read = listed_revision(&app, &cookie, "keys", "desktop").await;
    // A stamp behind or ahead of the row's, the row's stamp under the next incarnation, and an incarnation past the
    // token's share: a view the row no longer matches, refused as stale rather than as a malformed token.
    for sent in [read - 1, read + 1, read + (1 << 42), i64::MAX as u64] {
        let stale = patch(
            &app,
            "/admin/keys/desktop",
            &format!(r#"{{"label":"Moved","expected_revision":{sent}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(stale.status(), 409, "{sent}");
        assert_eq!(
            stale.headers().get("x-phoebis-error-code").unwrap(),
            "stale_edit",
            "{sent}"
        );
        assert_eq!(
            json(stale).await["error"],
            "the key changed while it was being edited, so reload and try again",
            "{sent}"
        );
    }
    assert_eq!(store.api_key("desktop").unwrap().unwrap().label, "Desktop");
}

#[tokio::test]
async fn a_key_edit_onto_a_missing_pool_answers_404_ahead_of_a_stale_expected_revision() {
    let (app, _up, _store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let read = listed_revision(&app, &cookie, "keys", "desktop").await;
    // The row's stamp under the next incarnation, which the fence refuses as stale.
    let sent = read + (1 << 42);
    let refused = patch(
        &app,
        "/admin/keys/desktop",
        &format!(r#"{{"pool_id":"gone","expected_revision":{sent}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(refused.status(), 404);
    assert_eq!(json(refused).await["error"], "pool not found");
}

#[tokio::test]
async fn a_key_create_onto_a_missing_pool_answers_404_ahead_of_a_label_past_256_bytes() {
    let (app, _up, _store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let long = "x".repeat(257);
    let refused = post(
        &app,
        "/admin/keys",
        &format!(r#"{{"id":"desktop","label":"{long}","pool_id":"gone"}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            refused.status().as_u16(),
            json(refused).await["error"].clone()
        ),
        (404, serde_json::json!("pool not found"))
    );
}

#[tokio::test]
async fn a_key_create_with_a_taken_id_answers_409_ahead_of_a_missing_pool() {
    let (app, _up, _store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let refused = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"gone"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            refused.status().as_u16(),
            json(refused).await["error"].clone()
        ),
        (409, serde_json::json!("a key with this id exists"))
    );
}

// The parked edit blocks a thread of the blocking pool until the hold is released, and the workers serve the requests
// the case sends meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_key_edit_answers_404_when_the_key_is_deleted_while_it_is_saved() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let stale = listed_revision(&app, &cookie, "keys", "desktop").await - 1;
    let hold = store.debug_hold_next_key_write();
    let edit = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/keys/desktop",
                &format!(r#"{{"label":"Moved","expected_revision":{stale}}}"#),
                Some(&cookie),
            )
            .await
        }
    });
    until_parked_or_answered(|| hold.is_parked(), &edit).await;
    assert_eq!(
        delete(&app, "/admin/keys/desktop", Some(&cookie))
            .await
            .status(),
        204
    );
    hold.release();
    let answered = edit.await.unwrap();
    assert_eq!(answered.status(), 404);
    assert_eq!(json(answered).await["error"], "key not found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_key_write_whose_client_left_during_its_store_call_still_reloads_the_router() {
    let (app, _up, store, router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    let created = json(
        post(
            &app,
            "/admin/keys",
            r#"{"id":"desktop","label":"Desktop","pool_id":"main"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let secret = created["secret"].as_str().unwrap().to_string();
    assert!(router.snapshot().authenticate(&secret, common::NOW).is_ok());
    let hold = store.debug_hold_next_key_write();
    let edit = tokio::spawn({
        let (app, cookie) = (app.clone(), cookie.clone());
        async move {
            patch(
                &app,
                "/admin/keys/desktop",
                r#"{"enabled":false}"#,
                Some(&cookie),
            )
            .await
        }
    });
    until_parked(|| hold.is_parked()).await;
    // A client that closes its connection drops the handler's future where it waits, as the abort does here.
    edit.abort();
    // Bounded, since a store call on the handler's own task cannot be aborted while the write is parked.
    let ended = tokio::time::timeout(Duration::from_secs(5), edit).await;
    assert!(ended
        .expect("the aborted edit never ended")
        .unwrap_err()
        .is_cancelled());
    hold.release();
    fake_upstream::wait_for(Duration::from_secs(5), || {
        (!store.api_key("desktop").unwrap().unwrap().enabled).then_some(())
    })
    .await;
    fake_upstream::wait_for(Duration::from_secs(5), || {
        router
            .snapshot()
            .authenticate(&secret, common::NOW)
            .is_err()
            .then_some(())
    })
    .await;
}

#[tokio::test]
async fn a_key_edit_with_the_fresh_stamp_lands_and_the_stamp_moves() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    let read = listed_revision(&app, &cookie, "keys", "desktop").await;
    let body = format!(r#"{{"label":"Moved","expected_revision":{read}}}"#);
    let fresh = patch(&app, "/admin/keys/desktop", &body, Some(&cookie)).await;
    assert_eq!(fresh.status(), 200);
    assert!(json(fresh).await["revision"].as_u64().unwrap() > read);
    assert_eq!(store.api_key("desktop").unwrap().unwrap().label, "Moved");
    let again = patch(&app, "/admin/keys/desktop", &body, Some(&cookie)).await;
    assert_eq!(
        again.status(),
        409,
        "the write moved the stamp the body still names"
    );
}

#[tokio::test]
async fn a_malformed_expected_revision_on_a_key_answers_400_and_writes_nothing() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    pool_and_key(&app, &cookie).await;
    for value in ["null", r#""later""#, "1.5", "-1"] {
        let refused = patch(
            &app,
            "/admin/keys/desktop",
            &format!(r#"{{"label":"Moved","expected_revision":{value}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(refused.status(), 400, "{value}");
        assert_eq!(
            json(refused).await["error"],
            "expected_revision is the revision the row was read at",
            "{value}"
        );
        assert_eq!(
            store.api_key("desktop").unwrap().unwrap().label,
            "Desktop",
            "{value}"
        );
    }
}

// A token no row carries, which an edit would refuse as stale: a create has no row to fence on, so it lands.
#[tokio::test]
async fn a_pool_create_accepts_expected_revision_and_ignores_it() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority","expected_revision":1}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(store.pool("main").unwrap().unwrap().label, "Main");
}

#[tokio::test]
async fn a_key_create_accepts_expected_revision_and_ignores_it() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    assert_eq!(
        post(
            &app,
            "/admin/pools",
            r#"{"id":"main","label":"Main","strategy":"priority"}"#,
            Some(&cookie),
        )
        .await
        .status(),
        201
    );
    let created = post(
        &app,
        "/admin/keys",
        r#"{"id":"desktop","label":"Desktop","pool_id":"main","expected_revision":1}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    assert_eq!(store.api_key("desktop").unwrap().unwrap().label, "Desktop");
}

/// The `revision` a pool or key answer carried.
async fn answered_revision(response: axum::response::Response) -> u64 {
    json(response).await["revision"].as_u64().unwrap()
}

/// A pool and a key read, deleted and created again under their ids: the predecessor's `revision` is refused, and so
/// is the predecessor's incarnation at the replacement's own stamp, which an editor would hold had both writes landed
/// in one millisecond. The replacement's `revision` lands.
#[tokio::test]
async fn a_stale_token_across_a_recreation_answers_stale_edit_for_a_pool_and_a_key() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let pool_body = r#"{"id":"spare","label":"Spare","strategy":"priority"}"#;
    let key_body = r#"{"id":"laptop","label":"Laptop","pool_id":"spare"}"#;
    assert_eq!(
        post(&app, "/admin/pools", pool_body, Some(&cookie))
            .await
            .status(),
        201
    );
    let old_pool = listed_revision(&app, &cookie, "pools", "spare").await;
    assert_eq!(
        post(&app, "/admin/keys", key_body, Some(&cookie))
            .await
            .status(),
        201
    );
    let old_key = listed_revision(&app, &cookie, "keys", "laptop").await;
    assert_eq!(
        delete(&app, "/admin/keys/laptop", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        delete(&app, "/admin/pools/spare", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        post(&app, "/admin/pools", pool_body, Some(&cookie))
            .await
            .status(),
        201
    );
    assert_eq!(
        post(&app, "/admin/keys", key_body, Some(&cookie))
            .await
            .status(),
        201
    );
    let pool_row = store.pool("spare").unwrap().unwrap();
    let key_row = store.api_key("laptop").unwrap().unwrap();
    for (path, sent, stale) in [
        (
            "/admin/pools/spare",
            old_pool,
            "the pool changed while it was being edited, so reload and try again",
        ),
        (
            "/admin/pools/spare",
            phoebis_store::stamp_token(1, pool_row.updated_at),
            "the pool changed while it was being edited, so reload and try again",
        ),
        (
            "/admin/keys/laptop",
            old_key,
            "the key changed while it was being edited, so reload and try again",
        ),
        (
            "/admin/keys/laptop",
            phoebis_store::stamp_token(1, key_row.updated_at),
            "the key changed while it was being edited, so reload and try again",
        ),
    ] {
        let refused = patch(
            &app,
            path,
            &format!(r#"{{"label":"Stale","expected_revision":{sent}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(refused.status(), 409, "{path} {sent}");
        assert_eq!(
            refused.headers().get("x-phoebis-error-code").unwrap(),
            "stale_edit",
            "{path} {sent}"
        );
        assert_eq!(json(refused).await["error"], stale, "{path} {sent}");
    }
    assert_eq!(
        (
            store.pool("spare").unwrap().unwrap().label,
            store.api_key("laptop").unwrap().unwrap().label
        ),
        ("Spare".to_string(), "Laptop".to_string()),
        "the stale edits wrote nothing"
    );
    for (list, id, path) in [
        ("pools", "spare", "/admin/pools/spare"),
        ("keys", "laptop", "/admin/keys/laptop"),
    ] {
        let fresh = listed_revision(&app, &cookie, list, id).await;
        let landed = patch(
            &app,
            path,
            &format!(r#"{{"label":"Fresh","expected_revision":{fresh}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(landed.status(), 200, "{path}");
    }
}

/// A pool and a key created, deleted and created again: the second `POST` answers the incarnation the store took, so
/// a console that edits straight from that answer sends a `revision` the row carries.
#[tokio::test]
async fn a_patch_with_the_revision_the_post_answered_lands_on_a_recreated_pool_and_key() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    let pool_body = r#"{"id":"spare","label":"Spare","strategy":"priority"}"#;
    let key_body = r#"{"id":"laptop","label":"Laptop","pool_id":"spare"}"#;
    let first_pool =
        answered_revision(post(&app, "/admin/pools", pool_body, Some(&cookie)).await).await;
    let first_key =
        answered_revision(post(&app, "/admin/keys", key_body, Some(&cookie)).await).await;
    assert_eq!(
        (first_pool >> 42, first_key >> 42),
        (1, 1),
        "a new id answers the first incarnation"
    );
    assert_eq!(
        delete(&app, "/admin/keys/laptop", Some(&cookie))
            .await
            .status(),
        204
    );
    assert_eq!(
        delete(&app, "/admin/pools/spare", Some(&cookie))
            .await
            .status(),
        204
    );
    let pool = answered_revision(post(&app, "/admin/pools", pool_body, Some(&cookie)).await).await;
    let key = answered_revision(post(&app, "/admin/keys", key_body, Some(&cookie)).await).await;
    assert_eq!(
        (pool >> 42, key >> 42),
        (2, 2),
        "each answer decodes to the incarnation the store took"
    );
    for (path, sent) in [("/admin/pools/spare", pool), ("/admin/keys/laptop", key)] {
        let landed = patch(
            &app,
            path,
            &format!(r#"{{"label":"Edited","expected_revision":{sent}}}"#),
            Some(&cookie),
        )
        .await;
        assert_eq!(landed.status(), 200, "{path}");
    }
    assert_eq!(
        (
            store.pool("spare").unwrap().unwrap().label,
            store.api_key("laptop").unwrap().unwrap().label
        ),
        ("Edited".to_string(), "Edited".to_string())
    );
}

/// Each pool write answers the stamp it wrote, the one the next fenced edit reads back.
#[tokio::test]
async fn every_pool_write_answers_the_stamp_it_wrote() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    let stored = || async {
        json(get(&app, "/admin/pools", Some(&cookie)).await).await["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pool| pool["id"] == "bare")
            .cloned()
            .unwrap()
    };

    let created = post(
        &app,
        "/admin/pools",
        r#"{"id":"bare","label":"Bare"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let created = json(created).await;
    let row = stored().await;
    assert_eq!(
        (
            created["created_at"].as_i64(),
            created["updated_at"].as_i64()
        ),
        (row["created_at"].as_i64(), row["updated_at"].as_i64())
    );

    let patched = json(
        patch(
            &app,
            "/admin/pools/bare",
            r#"{"label":"Renamed"}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let row = stored().await;
    assert_eq!(patched["updated_at"].as_i64(), row["updated_at"].as_i64());

    let members = json(
        put(
            &app,
            "/admin/pools/bare/members",
            r#"{"members":[{"account_id":"direct","priority":0}]}"#,
            Some(&cookie),
        )
        .await,
    )
    .await;
    let row = stored().await;
    assert_eq!(members["updated_at"].as_i64(), row["updated_at"].as_i64());
}

#[tokio::test]
async fn a_pool_edit_through_the_route_reads_on_the_routing_log_as_the_pairs_of_the_fields_it_changed(
) {
    // The mirror reads the change log every `event_poll`, so a short one lands the edit's row inside the wait.
    let parts = common::admin_parts_full_retained(phoebis_ledger::LedgerConfig {
        event_poll: std::time::Duration::from_millis(20),
        ..phoebis_ledger::LedgerConfig::default()
    })
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let created = post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let created = json(created).await;
    let patched = patch(
        &parts.app,
        "/admin/pools/main",
        r#"{"label":"Main pool","in_flight_cap":4}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(patched.status(), 200);
    let edit = |page: &serde_json::Value| {
        page["rows"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["detail"]["kind"] == "pool_updated")
                .cloned()
        })
    };
    let page = common::wait_json(
        &parts.app,
        &format!(
            "/admin/routing-log?kinds=registry_changed&from={}&to={}",
            common::NOW - 60_000,
            common::NOW + 60_000
        ),
        &cookie,
        |page| edit(page).is_some(),
    )
    .await;
    let edit = edit(&page).unwrap();
    assert_eq!(
        (&edit["detail"]["target"], &edit["detail"]["diff"]),
        (
            &serde_json::json!("main"),
            &serde_json::json!({
                "label": { "from": "Main", "to": "Main pool" },
                "in_flight_cap": { "from": created["in_flight_cap"], "to": 4 },
            })
        ),
        "the two fields the edit changed, each with its value before and after"
    );
}

/// The diff of the newest `registry_changed` row of `kind` for `target`, once the ledger's mirror lands it on the
/// routing log.
async fn landed_diff(
    app: &axum::Router,
    cookie: &str,
    kind: &str,
    target: &str,
) -> serde_json::Value {
    let row = |page: &serde_json::Value| {
        page["rows"].as_array().and_then(|rows| {
            rows.iter()
                .find(|row| row["detail"]["kind"] == kind && row["detail"]["target"] == target)
                .cloned()
        })
    };
    let page = common::wait_json(
        app,
        &format!(
            "/admin/routing-log?kinds=registry_changed&from={}&to={}",
            common::NOW - 60_000,
            common::NOW + 60_000
        ),
        cookie,
        |page| row(page).is_some(),
    )
    .await;
    row(&page).unwrap()["detail"]["diff"].clone()
}

#[tokio::test]
async fn a_pool_created_without_a_keepalive_policy_stores_the_default_policy_whole_and_its_created_row_names_the_four_members(
) {
    // The mirror reads the change log every `event_poll`, so a short one lands the create's row inside the wait.
    let parts = common::admin_parts_full_retained(phoebis_ledger::LedgerConfig {
        event_poll: std::time::Duration::from_millis(20),
        ..phoebis_ledger::LedgerConfig::default()
    })
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let created = post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let default = phoebis_session_engine::KeepalivePolicy::default();
    let snapshot = landed_diff(&parts.app, &cookie, "pool_created", "main").await;
    let policy: serde_json::Map<String, serde_json::Value> = snapshot
        .as_object()
        .unwrap()
        .iter()
        .filter(|(field, _)| field.starts_with("keepalive."))
        .map(|(field, value)| (field.clone(), value.clone()))
        .collect();
    let default = serde_json::to_value(&default).unwrap();
    assert_eq!(
        serde_json::Value::Object(policy),
        serde_json::json!({
            "keepalive.enabled": default["enabled"],
            "keepalive.max_idle_seconds": default["max_idle_seconds"],
            "keepalive.max_parked_seconds": default["max_parked_seconds"],
            "keepalive.scheduled_horizon_seconds": default["scheduled_horizon_seconds"],
        }),
        "the create's snapshot names each member of the stored policy with its value"
    );
}

#[tokio::test]
async fn a_pool_save_naming_the_keepalive_policy_an_empty_stored_policy_reads_as_writes_no_row_and_keeps_its_stamp_and_its_text(
) {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    // The store takes the text `{}`, which reads as the defaults, so a row the route did not write can hold it.
    store
        .insert_pool(
            &phoebis_store::PoolRow {
                label: "Legacy".into(),
                ..phoebis_store::PoolRow::for_tests("legacy")
            },
            "test",
        )
        .unwrap();
    let read = store.pool("legacy").unwrap().unwrap();
    let start = store.newest_registry_change_id().unwrap().unwrap_or(0);
    let saved = patch(
        &app,
        "/admin/pools/legacy",
        &format!(
            r#"{{"keepalive":{}}}"#,
            serde_json::to_string(&phoebis_session_engine::KeepalivePolicy::default()).unwrap()
        ),
        Some(&cookie),
    )
    .await;
    assert_eq!(saved.status(), 200);
    let saved = json(saved).await;
    let after = store.pool("legacy").unwrap().unwrap();
    assert_eq!(
        (
            saved["updated_at"].as_i64(),
            after.updated_at,
            after.keepalive_json.as_str()
        ),
        (Some(read.updated_at), read.updated_at, "{}"),
        "the save answers the stamp it read, and the row keeps its stamp and its stored text"
    );
    assert_eq!(
        store.registry_changes_after(start, 100).unwrap().len(),
        0,
        "the change log the routing log mirrors gains no row"
    );
}

#[tokio::test]
async fn a_pool_policy_edit_through_the_route_reads_on_the_routing_log_as_the_dotted_member_it_moved_and_over_an_empty_stored_policy_as_each_member_with_a_value_from_null(
) {
    // The mirror reads the change log every `event_poll`, so a short one lands each edit's row inside the wait.
    let parts = common::admin_parts_full_retained(phoebis_ledger::LedgerConfig {
        event_poll: std::time::Duration::from_millis(20),
        ..phoebis_ledger::LedgerConfig::default()
    })
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let created = post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main","strategy":"priority"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let created = json(created).await;
    // The store takes the text `{}`, so a row the route did not write can hold it.
    parts
        .store
        .insert_pool(
            &phoebis_store::PoolRow {
                label: "Legacy".into(),
                ..phoebis_store::PoolRow::for_tests("legacy")
            },
            "test",
        )
        .unwrap();
    for id in ["main", "legacy"] {
        let patched = patch(
            &parts.app,
            &format!("/admin/pools/{id}"),
            r#"{"keepalive":{"max_idle_seconds":86400}}"#,
            Some(&cookie),
        )
        .await;
        assert_eq!(patched.status(), 200, "{id}");
    }
    assert_eq!(
        landed_diff(&parts.app, &cookie, "pool_updated", "main").await,
        serde_json::json!({
            "keepalive.max_idle_seconds": {
                "from": created["keepalive"]["max_idle_seconds"],
                "to": 86400
            },
        }),
        "the one member the edit moved, on a pool whose create stored its policy whole"
    );
    // The edit writes the policy whole: `enabled` at its default false and the moved idle bound carry a value, while
    // the parked and horizon bounds stay null.
    assert_eq!(
        landed_diff(&parts.app, &cookie, "pool_updated", "legacy").await,
        serde_json::json!({
            "keepalive.enabled": { "from": null, "to": false },
            "keepalive.max_idle_seconds": { "from": null, "to": 86400 },
        }),
        "the first edit over an empty stored policy names each member it gave a value, from null, and no null beside \
         a missing member"
    );
}

#[tokio::test]
async fn a_pool_edit_of_five_hour_shedding_reads_on_the_routing_log_under_the_stored_name_load_shedding(
) {
    // The mirror reads the change log every `event_poll`, so a short one lands the edit's row inside the wait.
    let parts = common::admin_parts_full_retained(phoebis_ledger::LedgerConfig {
        event_poll: std::time::Duration::from_millis(20),
        ..phoebis_ledger::LedgerConfig::default()
    })
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let created = post(
        &parts.app,
        "/admin/pools",
        r#"{"id":"main","label":"Main"}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let edited = patch(
        &parts.app,
        "/admin/pools/main",
        r#"{"five_hour_shedding":false}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(edited.status(), 200);
    assert_eq!(
        landed_diff(&parts.app, &cookie, "pool_updated", "main").await,
        serde_json::json!({ "load_shedding": { "from": true, "to": false } }),
        "the change record names the switch by the column it writes"
    );
}

#[tokio::test]
async fn a_pool_save_that_keeps_its_member_list_reads_on_the_routing_log_as_one_pool_edit_and_a_save_that_changes_nothing_as_none(
) {
    // The mirror reads the change log every `event_poll`, so a short one lands each save's rows inside the wait.
    let parts = common::admin_parts_full_retained(phoebis_ledger::LedgerConfig {
        event_poll: std::time::Duration::from_millis(20),
        ..phoebis_ledger::LedgerConfig::default()
    })
    .await;
    let cookie = login(&parts.app, "admin-secret").await;
    let members = r#"[{"account_id":"direct","priority":0,"budget_daily_usd":5}]"#;
    let created = post(
        &parts.app,
        "/admin/pools",
        &format!(r#"{{"id":"main","label":"Main","strategy":"priority","members":{members}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(created.status(), 201);
    let created = json(created).await;
    let log = format!(
        "/admin/routing-log?kinds=registry_changed&from={}&to={}",
        common::NOW - 60_000,
        common::NOW + 60_000
    );
    let kinds = |page: &serde_json::Value| {
        let mut kinds: Vec<String> = page["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|row| row["detail"]["kind"].as_str().map(str::to_string))
            .collect();
        kinds.sort();
        kinds
    };
    common::wait_json(&parts.app, &log, &cookie, |page| kinds(page).len() == 2).await;

    let patched = patch(
        &parts.app,
        "/admin/pools/main",
        &format!(r#"{{"in_flight_cap":4,"members":{members}}}"#),
        Some(&cookie),
    )
    .await;
    assert_eq!(patched.status(), 200);
    let page = common::wait_json(&parts.app, &log, &cookie, |page| {
        kinds(page).iter().any(|kind| kind == "pool_updated")
    })
    .await;
    let after_edit = ["pool_created", "pool_members_set", "pool_updated"];
    assert_eq!(
        kinds(&page),
        after_edit,
        "the changed setting's row beside the create's two, and none for the list written back unchanged"
    );

    let read = json(get(&parts.app, "/admin/pools", Some(&cookie)).await).await["pools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pool| pool["id"] == "main")
        .cloned()
        .unwrap();
    let unchanged = |revision: &serde_json::Value| {
        format!(r#"{{"in_flight_cap":4,"members":{members},"expected_revision":{revision}}}"#)
    };
    let start = parts
        .store
        .newest_registry_change_id()
        .unwrap()
        .unwrap_or(0);
    let saved = patch(
        &parts.app,
        "/admin/pools/main",
        &unchanged(&read["revision"]),
        Some(&cookie),
    )
    .await;
    assert_eq!(saved.status(), 200);
    let saved = json(saved).await;
    assert_eq!(
        (&saved["revision"], &saved["updated_at"]),
        (&read["revision"], &read["updated_at"]),
        "a save that changes nothing answers the revision and the stamp the read carried"
    );
    // The route answers once its write has committed, so the change log the routing log mirrors is final here.
    assert_eq!(
        parts
            .store
            .registry_changes_after(start, 100)
            .unwrap()
            .len(),
        0,
        "the change log the routing log mirrors gains no row"
    );
    let stale = patch(
        &parts.app,
        "/admin/pools/main",
        &unchanged(&created["revision"]),
        Some(&cookie),
    )
    .await;
    assert_eq!(
        stale.status(),
        409,
        "the same save from a read before the edit is stale"
    );
}

/// Creates each id as an unpaired OAuth account through the route: a feature selection reads the account's kind
/// alone.
async fn oauth_accounts(app: &axum::Router, cookie: &str, ids: &[&str]) {
    for id in ids {
        let body = format!(r#"{{"id":"{id}","kind":"oauth","label":"{id}"}}"#);
        assert_eq!(
            post(app, "/admin/accounts", &body, Some(cookie))
                .await
                .status(),
            201,
            "{id}"
        );
    }
}

/// Posts each body to the create route under `path`, each answering 201.
async fn created(app: &axum::Router, cookie: &str, path: &str, bodies: &[&str]) {
    for body in bodies {
        assert_eq!(
            post(app, path, body, Some(cookie)).await.status(),
            201,
            "{body}"
        );
    }
}

/// The row of `GET /admin/{list}` under `id`, where `list` names the route and its answer's member alike.
async fn listed(app: &axum::Router, cookie: &str, list: &str, id: &str) -> serde_json::Value {
    json(get(app, &format!("/admin/{list}"), Some(cookie)).await).await[list]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == id)
        .cloned()
        .unwrap()
}

#[tokio::test]
async fn a_feature_selection_names_any_oauth_account_and_refuses_an_api_key_account_and_an_unknown_id(
) {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    oauth_accounts(&app, &cookie, &["a"]).await;
    created(
        &app,
        &cookie,
        "/admin/pools",
        &[
            r#"{"id":"one","label":"One","strategy":"priority","members":[{"account_id":"a","priority":0}]}"#,
            r#"{"id":"two","label":"Two","strategy":"priority"}"#,
        ],
    )
    .await;
    created(
        &app,
        &cookie,
        "/admin/keys",
        &[r#"{"id":"k","label":"K","pool_id":"one"}"#],
    )
    .await;
    let selected = serde_json::json!({"artifacts": "a", "connectors": null});
    let answer = patch(
        &app,
        "/admin/pools/two",
        r#"{"feature_accounts":{"artifacts":"a"}}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            answer.status().as_u16(),
            json(answer).await["feature_accounts"].clone()
        ),
        (200, selected.clone()),
        "a member of another pool is selected"
    );
    let mut refusals = Vec::new();
    for (method, path, body) in [
        (
            "PATCH",
            "/admin/pools/two",
            r#"{"feature_accounts":{"connectors":"direct"}}"#,
        ),
        (
            "PATCH",
            "/admin/pools/two",
            r#"{"feature_accounts":{"connectors":"ghost"}}"#,
        ),
        (
            "PATCH",
            "/admin/keys/k",
            r#"{"feature_accounts":{"artifacts":{"mode":"account","account_id":"direct"}}}"#,
        ),
        (
            "POST",
            "/admin/pools",
            r#"{"id":"three","label":"Three","strategy":"priority","feature_accounts":{"connectors":"direct"}}"#,
        ),
        (
            "POST",
            "/admin/keys",
            r#"{"id":"j","label":"J","pool_id":"one","feature_accounts":{"artifacts":{"mode":"account","account_id":"direct"}}}"#,
        ),
    ] {
        let refused = match method {
            "POST" => post(&app, path, body, Some(&cookie)).await,
            _ => patch(&app, path, body, Some(&cookie)).await,
        };
        refusals.push((
            refused.status().as_u16(),
            json(refused).await["error"].clone(),
        ));
    }
    let api_key_account = (
        400,
        serde_json::json!("feature_accounts names account direct, which is an API-key account"),
    );
    assert_eq!(
        refusals,
        [
            api_key_account.clone(),
            (
                400,
                serde_json::json!("feature_accounts names account ghost, which does not exist")
            ),
            api_key_account.clone(),
            api_key_account.clone(),
            api_key_account,
        ]
    );
    assert_eq!(
        listed(&app, &cookie, "pools", "two").await["feature_accounts"],
        selected,
        "the refused writes left the pool as the first write left it"
    );
}

#[tokio::test]
async fn a_pool_save_that_drops_the_selected_member_keeps_the_selection() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    oauth_accounts(&app, &cookie, &["a"]).await;
    created(
        &app,
        &cookie,
        "/admin/pools",
        &[
            r#"{"id":"one","label":"One","strategy":"priority","members":[{"account_id":"a","priority":0}],"feature_accounts":{"artifacts":"a"}}"#,
        ],
    )
    .await;
    assert_eq!(
        patch(&app, "/admin/pools/one", r#"{"members":[]}"#, Some(&cookie))
            .await
            .status(),
        200
    );
    let saved = listed(&app, &cookie, "pools", "one").await;
    assert_eq!(
        (&saved["members"], &saved["feature_accounts"]),
        (
            &serde_json::json!([]),
            &serde_json::json!({"artifacts": "a", "connectors": null})
        )
    );
}

#[tokio::test]
async fn a_key_moved_to_another_pool_keeps_its_overrides() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    oauth_accounts(&app, &cookie, &["a"]).await;
    created(
        &app,
        &cookie,
        "/admin/pools",
        &[
            r#"{"id":"one","label":"One","strategy":"priority"}"#,
            r#"{"id":"two","label":"Two","strategy":"priority"}"#,
        ],
    )
    .await;
    created(
        &app,
        &cookie,
        "/admin/keys",
        &[
            r#"{"id":"k","label":"K","pool_id":"one","feature_accounts":{"artifacts":{"mode":"account","account_id":"a"},"connectors":{"mode":"none","account_id":null}}}"#,
        ],
    )
    .await;
    assert_eq!(
        patch(&app, "/admin/keys/k", r#"{"pool_id":"two"}"#, Some(&cookie))
            .await
            .status(),
        200
    );
    let moved = listed(&app, &cookie, "keys", "k").await;
    assert_eq!(
        (&moved["pool_id"], &moved["feature_accounts"]),
        (
            &serde_json::json!("two"),
            &serde_json::json!({
                "artifacts": {"mode": "account", "account_id": "a"},
                "connectors": {"mode": "none", "account_id": null}
            })
        )
    );
}

#[tokio::test]
async fn deleting_an_account_names_each_cleared_selection_in_its_change_row() {
    let (app, _up, store, _router) = common::admin_parts().await;
    let cookie = login(&app, "admin-secret").await;
    oauth_accounts(&app, &cookie, &["a", "b"]).await;
    created(
        &app,
        &cookie,
        "/admin/pools",
        &[
            r#"{"id":"one","label":"One","strategy":"priority"}"#,
            r#"{"id":"two","label":"Two","strategy":"priority","feature_accounts":{"connectors":"a"}}"#,
        ],
    )
    .await;
    created(
        &app,
        &cookie,
        "/admin/keys",
        &[
            r#"{"id":"k","label":"K","pool_id":"one","feature_accounts":{"artifacts":{"mode":"account","account_id":"a"}}}"#,
        ],
    )
    .await;
    for id in ["a", "b"] {
        assert_eq!(
            delete(&app, &format!("/admin/accounts/{id}"), Some(&cookie))
                .await
                .status(),
            204,
            "{id}"
        );
    }
    let deletions: Vec<(String, serde_json::Value)> = store
        .registry_changes_after(0, 1_000)
        .unwrap()
        .into_iter()
        .filter(|change| change.kind == "account_deleted")
        .map(|change| {
            (
                change.target,
                serde_json::from_str(&change.diff_json).unwrap(),
            )
        })
        .collect();
    assert_eq!(
        deletions,
        [
            (
                "a".to_string(),
                serde_json::json!({"feature_accounts_cleared": [
                    {"owner": "key", "owner_id": "k", "feature": "artifacts", "account_id": "a"},
                    {"owner": "pool", "owner_id": "two", "feature": "connectors", "account_id": "a"}
                ]})
            ),
            ("b".to_string(), serde_json::json!({})),
        ]
    );
}

#[tokio::test]
async fn a_null_for_a_keys_feature_word_is_refused() {
    let (app, _up) = common::admin_app().await;
    let cookie = login(&app, "admin-secret").await;
    oauth_accounts(&app, &cookie, &["a"]).await;
    created(
        &app,
        &cookie,
        "/admin/pools",
        &[r#"{"id":"one","label":"One","strategy":"priority"}"#],
    )
    .await;
    created(
        &app,
        &cookie,
        "/admin/keys",
        &[
            r#"{"id":"k","label":"K","pool_id":"one","feature_accounts":{"artifacts":{"mode":"account","account_id":"a"}}}"#,
        ],
    )
    .await;
    let refused = patch(
        &app,
        "/admin/keys/k",
        r#"{"feature_accounts":{"artifacts":null}}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(
        (
            refused.status().as_u16(),
            json(refused).await["error"].clone()
        ),
        (
            400,
            serde_json::json!(
                "feature_accounts.artifacts must be an object with mode and account_id"
            )
        )
    );
    assert_eq!(
        listed(&app, &cookie, "keys", "k").await["feature_accounts"]["artifacts"],
        serde_json::json!({"mode": "account", "account_id": "a"}),
        "the refused write left the key as it stood"
    );
    let saved = patch(
        &app,
        "/admin/keys/k",
        r#"{"feature_accounts":{"artifacts":{"mode":"none","account_id":null}}}"#,
        Some(&cookie),
    )
    .await;
    assert_eq!(saved.status(), 200);
    assert_eq!(
        listed(&app, &cookie, "keys", "k").await["feature_accounts"]["artifacts"],
        serde_json::json!({"mode": "none", "account_id": null})
    );
}
