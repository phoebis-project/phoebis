//! The router's own answer for a request that a line of the pool refuses on each account.
mod common;

use common::*;
use fake_upstream::{FakeUpstream, Rule};
use http_body_util::BodyExt;
use phoebis_bus::Outcome;
use phoebis_routing::{Report, UtilizationSample, WindowReading, WindowSource, SEVEN_DAY};
use tower::ServiceExt;

#[tokio::test]
async fn a_pool_at_its_weekly_ceiling_answers_accounts_protected() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let h = harness(
        &up,
        &[oauth("a", "sk-ant-oat01-AAAA", 0)],
        PoolSpec {
            weekly_ceiling: 0.9,
            ..PoolSpec::default()
        },
    )
    .await;
    let reset = NOW + 3_600_000;
    h.router
        .report(Report::Sample {
            account_id: "a".into(),
            sample: UtilizationSample::default().with(
                SEVEN_DAY,
                WindowReading {
                    utilization: 0.95,
                    reset: Some(reset),
                    observed_at: NOW,
                    source: WindowSource::Poll,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    h.router.samples().await.unwrap();
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", &fresh_session()))
        .await
        .unwrap();
    let header = |name: &str| resp.headers()[name].to_str().unwrap().to_string();
    assert_eq!(
        (
            resp.status().as_u16(),
            header("x-phoebis-error-code"),
            header("retry-after"),
            header("anthropic-ratelimit-unified-status"),
            header("anthropic-ratelimit-unified-reset"),
            header("anthropic-ratelimit-unified-representative-claim"),
        ),
        (
            429,
            "accounts_protected".into(),
            "3600".into(),
            "rejected".into(),
            "4600".into(),
            "seven_day".into(),
        )
    );
    let o = outcome(&resp);
    assert_eq!(
        (o.class, o.attempt),
        (Some(Outcome::Rejected), 0),
        "a refusal by the pool's policy, which no account was asked for"
    );
    let body: serde_json::Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(
        (
            body["error"]["type"].as_str(),
            body["error"]["message"].as_str()
        ),
        (
            Some("rate_limit_error"),
            Some("this pool refuses requests at its weekly ceiling")
        )
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}
