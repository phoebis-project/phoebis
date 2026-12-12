//! The processed rule list per key, and the model state path, which answers as any admin path nothing serves.
mod common;

use common::{get, json, login, NOW};
use phoebis_routing::{Generations, Report, MODEL_REJECTED_REASON};
use phoebis_store::{
    ApiKeyRow, CompanionPermissions, CooldownRow, CooldownScope, KeyFeatureAccounts, MemberWrite,
    ModelRule, OveragePolicy, PoolRow, RulesMode, Strategy,
};
use serde_json::json as j;

const MODEL: &str = "claude-haiku-4-5-20251001";
const OPUS_MODEL: &str = "claude-opus-5-20260301";

fn report_cooldown(account_id: &str, scope: &str, until: i64) -> Report {
    Report::Cooldown {
        account_id: account_id.into(),
        row: CooldownRow {
            account_id: account_id.into(),
            scope: CooldownScope::parse(scope).unwrap(),
            until,
            // The task stamps its own clock over this on arrival, so the value here does not matter.
            set_at: 0,
            reason: MODEL_REJECTED_REASON.into(),
            window: "model_rejection".into(),
            source_request_id: None,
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
    }
}

#[tokio::test]
async fn the_key_models_route_answers_the_processed_list_with_the_matching_cooldowns() {
    let parts = common::admin_parts_full().await;
    parts
        .store
        .insert_pool(
            &PoolRow {
                label: "Main".into(),
                strategy: Strategy::Priority,
                overage_policy: OveragePolicy::Allow,
                model_rules: vec![
                    ModelRule {
                        pattern: "claude-haiku-*".into(),
                        not: true,
                    },
                    ModelRule {
                        pattern: "claude-opus-*".into(),
                        not: true,
                    },
                ],
                prefer_subscription: false,
                created_at: NOW,
                updated_at: NOW,
                ..PoolRow::for_tests("main")
            },
            "test",
        )
        .unwrap();
    parts
        .store
        .set_pool_members(
            "main",
            &[
                MemberWrite {
                    account_id: "business".into(),
                    priority: 0,
                    budget_daily_usd: None,
                    budget_monthly_usd: None,
                },
                MemberWrite {
                    account_id: "direct".into(),
                    priority: 1,
                    budget_daily_usd: None,
                    budget_monthly_usd: None,
                },
            ],
            "test",
        )
        .unwrap();
    let secret = "phoebis-testkey0000000000000000000000000000000000";
    parts
        .store
        .insert_api_key(
            &ApiKeyRow {
                id: "desktop".into(),
                label: "Desktop".into(),
                notes: None,
                pool_id: "main".into(),
                enabled: true,
                revoked_at: None,
                expires_at: None,
                model_rules: vec![ModelRule {
                    pattern: "claude-opus-*".into(),
                    not: false,
                }],
                model_rules_mode: RulesMode::Extend,
                long_context_twins: true,
                companion_permissions: CompanionPermissions::default(),
                body_capture_hours: None,
                secret_digest: parts.store.api_key_digest(secret).to_vec(),
                prefix: phoebis_store::key_prefix(secret),
                incarnation: 1,
                created_at: NOW,
                updated_at: 0,
                rotated_at: None,
                last_used_at: None,
                retired_secret_last_used_at: None,
                auto_mode_server: None,
                feature_accounts: KeyFeatureAccounts::default(),
            },
            "test",
        )
        .unwrap();
    let cookie = login(&parts.app, "admin-secret").await;
    parts
        .router
        .report(report_cooldown(
            "business",
            &format!("model:{MODEL}"),
            NOW + 1_800_000,
        ))
        .await;
    parts
        .router
        .report(report_cooldown(
            "business",
            &format!("model:{OPUS_MODEL}"),
            NOW + 1_800_000,
        ))
        .await;

    let body = json(get(&parts.app, "/admin/keys/desktop/models", Some(&cookie)).await).await;
    assert_eq!(body["key_id"], "desktop");
    assert_eq!(body["pool_id"], "main");
    assert_eq!(body["model_rules_mode"], "extend");
    assert_eq!(body["long_context_twins"], true);
    let rules = body["rules"].as_array().unwrap();
    assert_eq!(
        rules.len(),
        3,
        "the key's allow entry, then the pool's two entries under extend"
    );
    assert_eq!(rules[0]["level"], "key");
    assert_eq!(rules[0]["pattern"], "claude-opus-*");
    assert_eq!(rules[0]["not"], false);
    assert_eq!(
        rules[0]["cooldowns"],
        j!([{ "account_id": "business", "scope": format!("model:{OPUS_MODEL}"), "reason": "model_rejected", "until": NOW + 1_800_000, "window": "model_rejection", "set_at": NOW }]),
        "the key's allow entry answers the opus cooldown its pattern matches"
    );
    assert_eq!(rules[1]["level"], "pool");
    assert_eq!(rules[1]["pattern"], "claude-haiku-*");
    assert_eq!(rules[1]["not"], true);
    assert!(
        rules[1]["cooldowns"].as_array().unwrap().is_empty(),
        "a denied model is never routed, so the matching haiku cooldown says nothing about this deny entry"
    );
    assert_eq!(rules[2]["level"], "pool");
    assert_eq!(rules[2]["pattern"], "claude-opus-*");
    assert_eq!(rules[2]["not"], true);
    assert!(
        rules[2]["cooldowns"].as_array().unwrap().is_empty(),
        "a denied model is never routed, so the matching opus cooldown says nothing about this deny entry"
    );

    assert_eq!(
        get(&parts.app, "/admin/keys/ghost/models", Some(&cookie))
            .await
            .status(),
        404,
        "an unknown key 404s"
    );
}

#[tokio::test]
async fn the_model_state_path_answers_the_catch_alls_404_behind_the_gate() {
    let parts = common::admin_parts_full().await;
    let cookie = login(&parts.app, "admin-secret").await;

    let signed_in = get(&parts.app, "/admin/models/state", Some(&cookie)).await;
    assert_eq!(
        signed_in.status(),
        404,
        "a session reads the path as one nothing serves"
    );
    assert_eq!(json(signed_in).await, j!({ "error": "not found" }));

    let anonymous = get(&parts.app, "/admin/models/state", None).await;
    assert_eq!(
        anonymous.status(),
        401,
        "without a session the gate answers before the path is read"
    );
    assert_eq!(json(anonymous).await, j!({ "error": "no admin session" }));
}
