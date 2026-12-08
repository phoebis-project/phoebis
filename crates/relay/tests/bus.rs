//! What the relay tells the bus, request by request.
mod common;
use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use common::*;
use fake_upstream::{FakeUpstream, Respond, Rule, SseEvent};
use http_body_util::BodyExt;
use phoebis_bus::{
    AdvisorIteration, AttemptOutcome, Bus, ClientFacts, Delivery, DiagnosticsSource, Event, Fork,
    Outcome, Phase, RequestComplete, RequestObserved, ResponseChunk, Subscriber,
};
use phoebis_profile::fixtures::{body, inference_head, BodyFixture, FixtureKind};
use phoebis_relay::{Limits, ProbeObstacle};
use phoebis_routing::{RouterEvent, Warmth, WarmthCause};
use tower::ServiceExt;

const A: &str = "sk-ant-oat01-AAAA";
const B: &str = "sk-ant-oat01-BBBB";
const REFUSED_DIAGNOSTICS: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"unknown field diagnostics."}}"#;

/// The events of one request in publish order, with the chunks pulled out beside them.
fn split(events: Vec<Event>) -> (Vec<Event>, Vec<ResponseChunk>) {
    let mut lifecycle = Vec::new();
    let mut chunks = Vec::new();
    for event in events {
        match event {
            Event::ResponseChunk(chunk) => chunks.push(chunk),
            other => lifecycle.push(other),
        }
    }
    (lifecycle, chunks)
}

/// The engine's probe marker under `key_id` at `key_generation`, its recipe last answered on `account` under the
/// incarnation the store holds for it.
fn marker(h: &Harness, key_id: &str, key_generation: i64, account: &str) -> phoebis_relay::Probe {
    phoebis_relay::Probe {
        key_id: key_id.into(),
        key_generation,
        holder: phoebis_routing::Holder {
            account_id: account.into(),
            incarnation: h.store.account(account).unwrap().unwrap().incarnation,
        },
    }
}

fn ev(event: &str, data: &str) -> SseEvent {
    SseEvent {
        event: event.into(),
        data: data.into(),
    }
}

fn stream_events() -> Vec<SseEvent> {
    vec![
        ev("ping", r#"{"type":"ping"}"#),
        ev(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":5,"cache_read_input_tokens":2,"cache_creation":{"ephemeral_5m_input_tokens":3,"ephemeral_1h_input_tokens":0}},"diagnostics":{"cache_miss_reason":{"type":"none"}}}}"#,
        ),
        ev(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ),
        ev(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{"}}"#,
        ),
        ev(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}"#,
        ),
        ev("message_stop", r#"{"type":"message_stop"}"#),
    ]
}

/// Everything the subscriber holds right now, without waiting for more, lifecycle events and chunks apart.
fn drain(sub: &mut Subscriber) -> (Vec<Event>, Vec<ResponseChunk>) {
    let mut events = Vec::new();
    while let Ok(e) = sub.events.try_recv() {
        events.push(e);
    }
    split(events)
}

/// The completion is published by the body task after the caller has the whole body, so it can land a
/// moment later than the response.
async fn drain_until_complete(sub: &mut Subscriber) -> (Vec<Event>, Vec<ResponseChunk>) {
    let give_up = std::time::Instant::now() + Duration::from_secs(2);
    let mut all = Vec::new();
    loop {
        while let Ok(e) = sub.events.try_recv() {
            all.push(e);
        }
        if all.iter().any(|e| matches!(e, Event::RequestComplete(_))) {
            return split(all);
        }
        assert!(
            std::time::Instant::now() < give_up,
            "no completion was published"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_streamed_request_publishes_observed_selected_head_chunks_and_complete_in_order() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Sse {
            status: 200,
            headers: vec![("request-id".into(), "req_up_1".into())],
            events: stream_events(),
            delay_between: Duration::from_millis(2),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let resp = h.app.clone().oneshot(stream_request(KEY)).await.unwrap();
    assert_eq!(resp.status(), 200);
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let (events, chunks) = drain_until_complete(&mut sub).await;
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("first event: {:?}", events[0])
    };
    assert_eq!(
        (
            observed.key_id.as_deref(),
            observed.pool_id.as_deref(),
            observed.stream,
            observed.canonical_model.as_str()
        ),
        (
            Some("desktop"),
            Some("main"),
            true,
            "claude-sonnet-4-5-20250929"
        )
    );
    assert!(observed.headers.iter().any(|(n, _)| n == "user-agent"));
    assert!(observed
        .headers
        .iter()
        .all(|(n, _)| n != "authorization" && n != "x-api-key"));
    assert_eq!(
        (observed.body.len(), observed.body_len),
        (
            0,
            phoebis_profile::fixtures::body(phoebis_profile::fixtures::BodyFixture::Oauth).len()
                as u64
        ),
        "a key that captures nothing in a pool that warms no cache sends the length alone"
    );
    assert_eq!(
        observed.body_capture_hours, 0,
        "the harness pool captures nothing"
    );
    let Event::AccountSelected(selected) = &events[1] else {
        panic!()
    };
    assert_eq!(
        (
            selected.attempt,
            selected.account_id.as_str(),
            selected.account_kind.as_str(),
            selected.usage_based
        ),
        (1, "a", "oauth", false)
    );
    assert!(
        selected.selection.is_some(),
        "a real request's own placement carries a trace"
    );
    let Event::ResponseHead(head) = &events[2] else {
        panic!()
    };
    assert_eq!(
        (head.attempt, head.status, head.outcome),
        (1, 200, AttemptOutcome::Succeeded)
    );
    assert!(
        selected.started_at <= head.written_at && head.written_at <= head.observed_at,
        "selected, written, head are in order"
    );
    assert!(
        head.first_event
            .as_ref()
            .is_some_and(|d| d.starts_with(br#"{"type":"message_start""#)),
        "the committing event rides on the head"
    );
    assert!(head
        .headers
        .iter()
        .any(|(n, v)| n == "request-id" && v == "req_up_1"));
    let Event::RequestComplete(complete) = &events[3] else {
        panic!()
    };
    assert_eq!(
        (
            complete.attempt,
            complete.account_id.as_deref(),
            complete.outcome,
            complete.status
        ),
        (1, Some("a"), Outcome::Succeeded, 200)
    );
    let usage = complete.usage.as_ref().unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.cache_write_5m_tokens,
            usage.cache_write_1h_tokens,
            usage.output_tokens
        ),
        (Some(5), Some(2), Some(3), Some(0), Some(7))
    );
    assert_eq!(usage.cache_miss_reason.as_deref(), Some("none"));
    assert!(
        complete.ttfb_ms.is_some()
            && complete.ttfc_ms.is_some()
            && complete.ttfc_ms >= complete.ttfb_ms
    );
    assert_eq!(complete.response_bytes, Some(body.len() as u64));
    assert_eq!(events.len(), 4);
    let joined: Vec<u8> = chunks.iter().flat_map(|c| c.body.to_vec()).collect();
    assert_eq!(
        joined,
        body.to_vec(),
        "the chunks are the decoded body, in order"
    );
    assert!(chunks.windows(2).all(|w| w[0].index < w[1].index));
    // The harness clock stands still, so the completion can only be shown not to precede the head.
    assert!(complete.status == 200 && head.observed_at <= complete.finished_at);
    let phases: Vec<&Phase> = chunks.iter().filter_map(|c| c.phase.as_ref()).collect();
    assert!(matches!(phases[0], Phase::MessageStart { usage } if usage.input_tokens == Some(5)));
    assert!(matches!(phases[1], Phase::FirstContentDelta));
    assert!(matches!(phases[2], Phase::ToolUseDelta));
    assert!(matches!(phases[3], Phase::MessageDelta { usage } if usage.output_tokens == Some(7)));
    up.shutdown().await;
}

/// A leg on a usage-based seat stamps the seat's class on the bus's selection and on the answer's outcome, the facts
/// the ledger's attempt row and a probe's settlement file the funding under.
#[tokio::test]
async fn a_usage_based_seats_selection_and_its_outcome_carry_the_class() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    h.store
        .set_profile(
            "a",
            r#"{"organization":{"rate_limit_tier":"default_claude_zero","seat_tier":"enterprise_usage_based"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_zero".into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    h.router.reload().await.unwrap();
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let served = outcome(&resp);
    let _ = resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let selected = events
        .iter()
        .find_map(|e| match e {
            Event::AccountSelected(selected) => Some(selected),
            _ => None,
        })
        .expect("the leg published its selection");
    assert_eq!(
        (
            selected.account_id.as_str(),
            selected.usage_based,
            served.usage_based
        ),
        ("a", true, true),
        "the selection and the outcome both carry the seat's class"
    );
    up.shutdown().await;
}

/// A reload that classes the plan seat usage-based while the upstream holds the leg's head leaves the leg on the
/// class it was dispatched under, so its settlement and its request row file one funding word.
#[tokio::test]
async fn a_class_change_while_the_head_is_held_leaves_the_outcome_on_the_selections_class() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Gated(Box::new(json_200())),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let app = h.app.clone();
    let request = tokio::spawn(async move {
        app.oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
            .await
            .unwrap()
    });
    wait_for(Duration::from_secs(5), || {
        (up.requests().len() == 1).then_some(())
    })
    .await;
    h.store
        .set_profile(
            "a",
            r#"{"organization":{"rate_limit_tier":"default_claude_zero","seat_tier":"enterprise_usage_based"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_zero".into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    h.router.reload().await.unwrap();
    assert!(
        h.router.snapshot().usage_based("a"),
        "the reload classes the seat while its head is held"
    );
    up.release();
    let resp = request.await.unwrap();
    assert_eq!(resp.status(), 200);
    let served = outcome(&resp);
    let _ = resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let selected = events
        .iter()
        .find_map(|e| match e {
            Event::AccountSelected(selected) => Some(selected),
            _ => None,
        })
        .expect("the leg published its selection");
    assert_eq!(
        (selected.usage_based, served.usage_based),
        (false, false),
        "the selection and the outcome read the one class the leg was dispatched under"
    );
    up.shutdown().await;
}

/// An operator can lower the global cap below a window a key or pool already holds. The stored value is not
/// rewritten, so what a request is allowed to keep is decided where the request is published.
#[tokio::test]
async fn a_capture_window_past_the_running_cap_is_published_at_the_cap() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus_limits(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec::default(),
        bus,
        Limits {
            body_capture_max_hours: 1,
            ..default_limits()
        },
    )
    .await;
    let mut pool = h.store.pool("main").unwrap().unwrap();
    pool.body_capture_hours = 72;
    h.store.update_pool(&pool, pool.updated_at, "test").unwrap();
    h.router.reload().await.unwrap();
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("first event: {:?}", events[0])
    };
    assert_eq!(
        observed.body_capture_hours, 1,
        "the window a request may keep is the running cap, not the one the pool was left holding"
    );
    up.shutdown().await;
}

const COUNT_BODY: &str =
    r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#;

/// Three requests on a key that captures nothing, in a pool whose stored policy holds the cache warming on. The engine
/// keeps the body of a client's inference on a key with the permission, so a body withheld there leaves a recipe
/// unarmed, while a key without the permission and a token count carry the length alone.
#[tokio::test]
async fn in_a_warming_pool_only_a_clients_inference_with_the_keys_permission_carries_its_body() {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(A, "/v1/messages", ok_with_id("msg_permitted"));
    up.push_credential_rule(A, "/v1/messages", json_answer(200, r#"{"input_tokens":7}"#));
    up.push_credential_rule(A, "/v1/messages", ok_with_id("msg_opted_out"));
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut pool = h.store.pool("main").unwrap().unwrap();
    pool.keepalive_json = r#"{"enabled": true}"#.into();
    h.store.update_pool(&pool, pool.updated_at, "test").unwrap();
    h.router.reload().await.unwrap();
    let sent = body(BodyFixture::Oauth);

    let permitted = observed_of(&h, &mut sub, stream_request(KEY)).await;
    let count = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("Authorization", format!("Bearer {KEY}"))
        .header("User-Agent", CLAUDE_CLI_USER_AGENT)
        .header("x-claude-code-session-id", "s-count")
        .body(Body::from(COUNT_BODY))
        .unwrap();
    let count = observed_of(&h, &mut sub, count).await;
    let mut key = h.store.api_key("desktop").unwrap().unwrap();
    key.companion_permissions.keepalive = false;
    h.store
        .update_api_key(&key, key.updated_at, "test")
        .unwrap();
    h.router.reload().await.unwrap();
    let opted_out = observed_of(&h, &mut sub, stream_request(KEY)).await;

    assert_eq!(
        [
            (permitted.body.len(), permitted.body_len),
            (opted_out.body.len(), opted_out.body_len),
            (count.body.len(), count.body_len),
        ],
        [
            (sent.len(), sent.len() as u64),
            (0, sent.len() as u64),
            (0, COUNT_BODY.len() as u64),
        ],
        "the inference with the permission, the same without it, and the token count with it"
    );
    assert_eq!(permitted.body.as_ref(), sent, "the body as received");
    up.shutdown().await;
}

#[tokio::test]
async fn a_held_stream_whose_first_event_is_a_rate_limit_error_records_its_attempt_as_rate_limited()
{
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body:
                br#"{"id":"msg_2","type":"message","usage":{"input_tokens":3,"output_tokens":4}}"#
                    .to_vec(),
        },
    }])
    .await;
    // The type spelled with an escaped underscore: the verdict's parse reads `rate_limit_error`, a search of the raw
    // bytes for the word does not.
    up.add_credential_rule(
        A,
        "/v1/messages",
        Respond::Sse {
            status: 200,
            headers: vec![],
            events: vec![SseEvent {
                event: "error".into(),
                data: r#"{"type":"error","error":{"type":"rate_limit\u005ferror","message":"slow down"}}"#
                    .into(),
            }],
            delay_between: Duration::from_millis(2),
        },
    );
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[oauth("a", A, 0), oauth("b", B, 1)],
        PoolSpec::default(),
        bus,
    )
    .await;
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let first = events
        .iter()
        .find_map(|e| match e {
            Event::ResponseHead(head) => Some(head),
            _ => None,
        })
        .expect("the first attempt's head");
    assert_eq!(
        (first.attempt, first.status, first.outcome),
        (1, 200, AttemptOutcome::RateLimited)
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_failover_publishes_a_head_per_attempt_and_the_completion_names_the_serving_account() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body:
                br#"{"id":"msg_2","type":"message","usage":{"input_tokens":3,"output_tokens":4}}"#
                    .to_vec(),
        },
    }])
    .await;
    up.add_credential_rule(A, "/v1/messages", json_429_unified(4_600, "five_hour"));
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[oauth("a", A, 0), oauth("b", B, 1)],
        PoolSpec::default(),
        bus,
    )
    .await;
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.into_body().collect().await.unwrap();
    let (events, chunks) = drain_until_complete(&mut sub).await;
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            Event::RequestObserved(_) => "observed",
            Event::AccountSelected(_) => "selected",
            Event::ResponseHead(_) => "head",
            Event::RequestComplete(_) => "complete",
            Event::ResponseChunk(_) => "chunk",
            Event::FeatureCall(_) => "feature_call",
        })
        .collect();
    assert_eq!(
        kinds,
        ["observed", "selected", "head", "selected", "head", "complete"]
    );
    let Event::ResponseHead(first) = &events[2] else {
        panic!()
    };
    assert_eq!(
        (first.attempt, first.status, first.outcome),
        (1, 429, AttemptOutcome::RateLimited)
    );
    let cooldown = first.cooldown.as_ref().unwrap();
    assert_eq!(
        (
            cooldown.scope.as_str(),
            cooldown.window.as_str(),
            cooldown.until
        ),
        ("account", "five_hour", 4_600_000 + 1_000)
    );
    let Event::AccountSelected(second) = &events[3] else {
        panic!()
    };
    assert_eq!((second.attempt, second.account_id.as_str()), (2, "b"));
    let Event::RequestComplete(complete) = &events[5] else {
        panic!()
    };
    assert_eq!(
        (
            complete.attempt,
            complete.account_id.as_deref(),
            complete.outcome
        ),
        (2, Some("b"), Outcome::Succeeded)
    );
    assert_eq!(
        complete
            .usage
            .as_ref()
            .map(|u| (u.input_tokens, u.output_tokens)),
        Some((Some(3), Some(4))),
        "a JSON 200 relayed through the body task still yields its usage"
    );
    assert!(
        complete.ttfc_ms.is_none(),
        "a JSON answer has no content delta"
    );
    let joined: Vec<u8> = chunks.iter().flat_map(|c| c.body.to_vec()).collect();
    assert_eq!(
        joined,
        br#"{"id":"msg_2","type":"message","usage":{"input_tokens":3,"output_tokens":4}}"#
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_gzipped_json_200_the_caller_accepts_arrives_decoded_with_its_usage_and_so_does_one_past_64_kib(
) {
    use std::io::Write;
    let small = br#"{"id":"msg_3","type":"message","usage":{"input_tokens":11,"output_tokens":2},"diagnostics":{"cache_miss_reason":{"type":"tools_changed"}}}"#;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(small).unwrap();
    let gz = encoder.finish().unwrap();
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![("content-encoding".into(), "gzip".into())],
            body: gz,
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut req = request_for(KEY, "claude-sonnet-4-5", "s1");
    set_header(&mut req, "accept-encoding", "gzip");
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        resp.headers()
            .get("content-encoding")
            .map(|v| v.to_str().unwrap()),
        None,
        "decoded although the caller reads gzip"
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.as_ref(), small);
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    let usage = complete
        .usage
        .as_ref()
        .expect("read off the answer the caller received");
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_miss_reason.as_deref()
        ),
        (Some(11), Some(2), Some("tools_changed"))
    );
    let padding = format!(
        r#"{{"id":"msg_4","type":"message","pad":"{}","usage":{{"input_tokens":1,"output_tokens":1}}}}"#,
        "x".repeat(200 * 1024)
    );
    up.set_rule_after(
        0,
        "/v1/messages",
        Respond::Json {
            status: 200,
            headers: vec![],
            body: padding.clone().into_bytes(),
        },
    );
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s2"))
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.len(), padding.len());
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        complete
            .usage
            .as_ref()
            .map(|u| (u.input_tokens, u.output_tokens)),
        Some((Some(1), Some(1))),
        "read up to the request bound, not 64 KiB"
    );
    // The same answer on a router whose request bound it outgrows: the client still gets every byte. The bound
    // sits above the 112 KiB fixture request, which a lower one would refuse before any answer.
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let bounded = harness_with_bus_limits(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec::default(),
        bus,
        Limits {
            max_request_bytes: 150 << 10,
            ..default_limits()
        },
    )
    .await;
    let resp = bounded
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s3"))
        .await
        .unwrap();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(body.len(), padding.len());
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert!(
        complete.usage.is_none(),
        "past the request bound the usage stays unknown"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn after_the_head_an_sse_error_fails_a_lost_upstream_reads_incomplete_and_a_deleted_account_cancels(
) {
    let after_head = vec![
        ev(
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":5}}}"#,
        ),
        ev(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ),
        ev(
            "error",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
        ),
    ];
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Sse {
            status: 200,
            headers: vec![],
            events: after_head,
            delay_between: Duration::from_millis(2),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let resp = h.app.clone().oneshot(stream_request(KEY)).await.unwrap();
    assert_eq!(
        resp.status(),
        200,
        "the head was committed before the error"
    );
    let _ = resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        (
            complete.outcome,
            complete.error_code.as_deref(),
            complete.status
        ),
        (Outcome::Failed, Some("overloaded_error"), 200),
        "the client got a 200 and the stream ended in an error"
    );
    assert_eq!(
        complete.usage.as_ref().and_then(|u| u.input_tokens),
        Some(5)
    );
    // The post-commit observer may have cooled the account on that error; the next leg needs it eligible.
    let _ = h
        .router
        .clear_cooldown("a", phoebis_store::CooldownScope::Account)
        .await;
    let _ = h
        .router
        .clear_cooldown(
            "a",
            phoebis_store::CooldownScope::Model("claude-sonnet-4-5".into()),
        )
        .await;
    // The upstream dies after the head: the body task reports the transport failure.
    up.set_rule_after(0, "/v1/messages", Respond::DropAfterHead);
    let resp = h.app.clone().oneshot(stream_request(KEY)).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        resp.into_body().collect().await.is_err(),
        "the body ends in an error"
    );
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        (complete.outcome, complete.error_code.as_deref()),
        (Outcome::Incomplete, Some("stream_cut")),
        "the body ended before its end"
    );
    // The account is deleted under a stalled stream: the completion says canceled with the client's 503.
    up.set_rule_after(
        0,
        "/v1/messages",
        Respond::Stall {
            status: 200,
            headers: vec![],
            events: vec![],
        },
    );
    let app = h.app.clone();
    let stalled = tokio::spawn(async move { app.oneshot(stream_request(KEY)).await.unwrap() });
    wait_for(Duration::from_secs(5), || {
        (up.requests().len() == 3).then_some(())
    })
    .await;
    h.store.delete_account("a", "test").unwrap();
    h.router.reload().await.unwrap();
    let resp = stalled.await.unwrap();
    assert_eq!(resp.status(), 503);
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        (
            complete.outcome,
            complete.error_code.as_deref(),
            complete.status
        ),
        (Outcome::Canceled, Some("account_canceled"), 503)
    );
    up.release();
    up.shutdown().await;
}

fn json_answer(status: u16, body: &str) -> Respond {
    Respond::Json {
        status,
        headers: vec![],
        body: body.as_bytes().to_vec(),
    }
}

/// Sends `request`, reads its answer to the end and returns the completion the relay published for it.
async fn completion_of(
    h: &Harness,
    sub: &mut Subscriber,
    request: Request<Body>,
) -> (u16, RequestComplete) {
    let resp = h.app.clone().oneshot(request).await.unwrap();
    let status = resp.status().as_u16();
    let _ = resp.into_body().collect().await;
    let (events, _) = drain_until_complete(sub).await;
    let complete = events
        .into_iter()
        .find_map(|event| match event {
            Event::RequestComplete(complete) => Some(complete),
            _ => None,
        })
        .expect("the request completed");
    (status, complete)
}

/// Sends `request`, reads its answer to the end and returns the observation the relay published for it.
async fn observed_of(h: &Harness, sub: &mut Subscriber, request: Request<Body>) -> RequestObserved {
    let resp = h.app.clone().oneshot(request).await.unwrap();
    let _ = resp.into_body().collect().await;
    let (events, _) = drain_until_complete(sub).await;
    events
        .into_iter()
        .find_map(|event| match event {
            Event::RequestObserved(observed) => Some(observed),
            _ => None,
        })
        .expect("the request was observed")
}

#[tokio::test]
async fn the_completion_event_names_the_members_source_and_the_writers_follow_it() {
    let up = FakeUpstream::start(vec![]).await;
    for respond in [
        ok_with_id("msg_client"),
        ok_with_id("msg_router"),
        ok_with_id("msg_gated"),
        json_answer(200, r#"{"input_tokens":7}"#),
        json_answer(400, REFUSED_DIAGNOSTICS),
        ok_with_id("msg_strip"),
    ] {
        up.push_credential_rule(A, "/v1/messages", respond);
    }
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec {
            cache_diagnostics: true,
            ..Default::default()
        },
        bus,
    )
    .await;

    let client = request_from_fixture(
        inference_head(FixtureKind::OauthFirstParty),
        body(BodyFixture::FirstParty),
        KEY,
    );
    let (status, complete) = completion_of(&h, &mut sub, client).await;
    assert_eq!(status, 200);
    assert_eq!(complete.diagnostics, Some(DiagnosticsSource::Client));

    let (status, complete) = completion_of(
        &h,
        &mut sub,
        request_for(KEY, "claude-sonnet-4-5", "s-router"),
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(complete.diagnostics, Some(DiagnosticsSource::Router));

    let mut gated = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        &without_tools(body(BodyFixture::Oauth), false),
        KEY,
    );
    set_header(&mut gated, "x-claude-code-session-id", "s-gated");
    let (status, complete) = completion_of(&h, &mut sub, gated).await;
    assert_eq!(status, 200);
    assert_eq!(
        complete.diagnostics, None,
        "the gate gave the body no member"
    );

    let count = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("Authorization", format!("Bearer {KEY}"))
        .header("User-Agent", CLAUDE_CLI_USER_AGENT)
        .header("x-claude-code-session-id", "s-count")
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}],"diagnostics":{"previous_message_id":null}}"#,
        ))
        .unwrap();
    let (status, complete) = completion_of(&h, &mut sub, count).await;
    assert_eq!(status, 200);
    assert_eq!(
        complete.diagnostics, None,
        "a token count records no source, a member of the client's included"
    );

    // Last, since the strip latches the account against the member and a later turn would carry none.
    let history = [user("u1"), assistant("a1"), user("u2")];
    let (status, complete) = completion_of(
        &h,
        &mut sub,
        conversation_request(KEY, "claude-sonnet-4-5", "s-strip", &history),
    )
    .await;
    assert_eq!(status, 200);
    let sent = up.requests();
    assert_eq!(sent.len(), 6, "the strip retried once on the same account");
    assert!(phoebis_cch::object_member_span(&sent[4].body, &["diagnostics"]).is_some());
    assert!(phoebis_cch::object_member_span(&sent[5].body, &["diagnostics"]).is_none());
    assert_eq!(
        complete.diagnostics, None,
        "the answering pass sent no member"
    );
    up.shutdown().await;
}

const THINKING_BINDING_BETA: &str = "thinking-binding-controls-2026-08-01";

#[tokio::test]
async fn a_thinking_beta_the_caller_sent_leaves_once_and_completes_as_the_clients_on_a_turn_and_a_count(
) {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(A, "/v1/messages", ok_with_id("msg_turn"));
    up.push_credential_rule(A, "/v1/messages", json_answer(200, r#"{"input_tokens":7}"#));
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec {
            thinking_diagnostics: true,
            ..Default::default()
        },
        bus,
    )
    .await;
    let mut turn = request_for(KEY, "claude-sonnet-4-5", "s-thinking");
    let list = format!(
        "{},{THINKING_BINDING_BETA}",
        turn.headers()["anthropic-beta"].to_str().unwrap()
    );
    set_header(&mut turn, "anthropic-beta", &list);
    let (status, complete) = completion_of(&h, &mut sub, turn).await;
    assert_eq!(status, 200);
    assert_eq!(
        beta_list(&up.requests()[0])
            .iter()
            .filter(|token| *token == THINKING_BINDING_BETA)
            .count(),
        1,
        "the caller's beta leaves once"
    );
    assert_eq!(
        complete.thinking_diagnostics,
        Some(DiagnosticsSource::Client)
    );

    let count = Request::builder()
        .method("POST")
        .uri("/v1/messages/count_tokens")
        .header("Authorization", format!("Bearer {KEY}"))
        .header("User-Agent", CLAUDE_CLI_USER_AGENT)
        .header("anthropic-beta", &list)
        .header("x-claude-code-session-id", "s-count")
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();
    let (status, complete) = completion_of(&h, &mut sub, count).await;
    assert_eq!(status, 200);
    assert_eq!(
        complete.thinking_diagnostics,
        Some(DiagnosticsSource::Client),
        "a token count whose caller sent the beta reads the client's"
    );
    up.shutdown().await;
}

/// A JSON 200 whose `diagnostics` member is `member`, written as its raw JSON value.
fn answer_with_diagnostics(id: &str, member: &str) -> Respond {
    json_answer(
        200,
        &format!(
            r#"{{"id":"{id}","type":"message","content":[],"usage":{{"input_tokens":1,"output_tokens":1}},"diagnostics":{member}}}"#
        ),
    )
}

/// A streamed 200 whose `message_start` and `message_delta` end with `head` and `delta`, each empty or a member led
/// by its comma.
fn stream_with_diagnostics(id: &str, head: &str, delta: &str) -> Respond {
    Respond::Sse {
        status: 200,
        headers: vec![],
        events: vec![
            ev(
                "message_start",
                &format!(
                    r#"{{"type":"message_start","message":{{"id":"{id}","usage":{{"input_tokens":1}}{head}}}}}"#
                ),
            ),
            ev(
                "message_delta",
                &format!(
                    r#"{{"type":"message_delta","delta":{{"stop_reason":"end_turn"}},"usage":{{"output_tokens":1}}{delta}}}"#
                ),
            ),
            ev("message_stop", r#"{"type":"message_stop"}"#),
        ],
        delay_between: Duration::from_millis(1),
    }
}

#[tokio::test]
async fn a_null_diagnostics_member_reads_none_only_where_the_body_named_a_message_and_a_null_reason_reads_pending(
) {
    const PENDING: &str = r#"{"cache_miss_reason":null}"#;
    const NULL_MEMBER: &str = r#","diagnostics":null"#;
    const PENDING_MEMBER: &str = r#","diagnostics":{"cache_miss_reason":null}"#;
    let up = FakeUpstream::start(vec![]).await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    // The pool's switch stays off, so a pass carries the member only where the client sent it.
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let named = || {
        let mut value: serde_json::Value = serde_json::from_slice(body(BodyFixture::Oauth))
            .expect("the fixture body is valid JSON");
        value["diagnostics"] = serde_json::json!({ "previous_message_id": "msg_prev" });
        let mut req = request_from_fixture(
            inference_head(FixtureKind::OauthNonFirstParty),
            &serde_json::to_vec(&value).expect("a Value always re-encodes"),
            KEY,
        );
        set_header(&mut req, "x-claude-code-session-id", "s-named");
        req
    };
    // The captured first-party body carries the member with a null id: a first turn, naming no message.
    let unnamed = || {
        request_from_fixture(
            inference_head(FixtureKind::OauthFirstParty),
            body(BodyFixture::FirstParty),
            KEY,
        )
    };
    let sourceless = |session: &str| request_for(KEY, "claude-sonnet-4-5", session);
    let read = |complete: &RequestComplete| {
        (
            complete.diagnostics,
            complete
                .usage
                .as_ref()
                .and_then(|u| u.cache_miss_reason.clone()),
        )
    };
    let client = Some(DiagnosticsSource::Client);
    let cases = [
        (
            named(),
            answer_with_diagnostics("msg_named_null", "null"),
            client,
            Some("none"),
            "a null member answering a body that named a message",
        ),
        (
            unnamed(),
            answer_with_diagnostics("msg_unnamed_null", "null"),
            client,
            Some("not_returned"),
            "a null member answering a body whose member named no message",
        ),
        (
            sourceless("s-null"),
            answer_with_diagnostics("msg_sourceless_null", "null"),
            None,
            Some("not_requested"),
            "a null member answering a body with no member",
        ),
        (
            unnamed(),
            answer_with_diagnostics("msg_unnamed_pending", PENDING),
            client,
            Some("pending"),
            "the pending shape answering a body that named no message",
        ),
        (
            sourceless("s-pending"),
            answer_with_diagnostics("msg_sourceless_pending", PENDING),
            None,
            Some("pending"),
            "the pending shape answering a body with no member",
        ),
        (
            sourceless("s-typed"),
            answer_with_diagnostics(
                "msg_sourceless_typed",
                r#"{"cache_miss_reason":{"type":"none"}}"#,
            ),
            None,
            Some("none"),
            "a type the upstream names",
        ),
        (
            named(),
            stream_with_diagnostics("msg_named_head", NULL_MEMBER, ""),
            client,
            Some("none"),
            "a streamed head's null member on a body that named a message",
        ),
        (
            unnamed(),
            stream_with_diagnostics("msg_unnamed_head", NULL_MEMBER, ""),
            client,
            Some("not_returned"),
            "a streamed head's null member on a body that named no message",
        ),
        (
            unnamed(),
            stream_with_diagnostics("msg_unnamed_head_pending", PENDING_MEMBER, ""),
            client,
            Some("pending"),
            "a streamed head's pending shape on a body that named no message",
        ),
        (
            named(),
            stream_with_diagnostics("msg_named_delta", "", NULL_MEMBER),
            client,
            Some("none"),
            "a delta's null member on a body that named a message",
        ),
        (
            unnamed(),
            stream_with_diagnostics("msg_unnamed_delta", "", NULL_MEMBER),
            client,
            Some("not_returned"),
            "a delta's null member on a body that named no message",
        ),
    ];
    let count = cases.len();
    for (request, respond, source, reason, case) in cases {
        up.push_credential_rule(A, "/v1/messages", respond);
        let (status, complete) = completion_of(&h, &mut sub, request).await;
        assert_eq!(status, 200, "{case}");
        assert_eq!(
            read(&complete),
            (source, reason.map(str::to_string)),
            "{case}"
        );
    }
    assert_eq!(up.requests().len(), count, "one pass per case");
    up.shutdown().await;
}

/// The upstream dies after the committed head, so the attempt drew no answer and the relay read no usage from it.
#[tokio::test]
async fn an_attempt_whose_answer_never_came_keeps_a_null_reason() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::DropAfterHead,
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (status, complete) = completion_of(&h, &mut sub, stream_request(KEY)).await;
    assert_eq!(status, 200);
    assert_eq!(complete.usage.and_then(|u| u.cache_miss_reason), None);
    up.shutdown().await;
}

/// Sends `request`, reads its 200 to the end and returns the request row and the attempts the ledger files from the
/// request's events.
async fn served_records_of(
    h: &Harness,
    sub: &mut Subscriber,
    request: Request<Body>,
) -> (
    phoebis_ledger::RequestRecord,
    Vec<phoebis_ledger::AttemptRecord>,
) {
    let resp = h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.into_body().collect().await;
    let mut assembler = phoebis_ledger::Assembler::new(std::sync::Arc::new(|| 0));
    common::drain_until_complete(sub)
        .await
        .into_iter()
        .flat_map(|event| assembler.observe(event))
        .find_map(|record| match record {
            phoebis_ledger::Record::Request {
                request, attempts, ..
            } => Some((request, attempts)),
            _ => None,
        })
        .expect("the request's ledger row with its attempts")
}

/// Sends `request`, reads its 200 to the end and returns the serving attempt the ledger files from the request's
/// events.
async fn served_attempt_of(
    h: &Harness,
    sub: &mut Subscriber,
    request: Request<Body>,
) -> phoebis_ledger::AttemptRecord {
    served_records_of(h, sub, request)
        .await
        .1
        .pop()
        .expect("the request's serving attempt")
}

/// The first answer reports 1,200 prompt tokens, all uncached, which the pin row keeps as the session's last size.
#[tokio::test]
async fn a_second_turn_on_its_pins_account_files_the_first_answers_prompt_size_on_its_attempt() {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        json_answer(
            200,
            r#"{"id":"msg_first","type":"message","content":[],"usage":{"input_tokens":1200,"output_tokens":1}}"#,
        ),
    );
    up.push_credential_rule(A, "/v1/messages", ok_with_id("msg_second"));
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let turn = || request_for(KEY, "claude-sonnet-4-5", "s-sized");
    served_attempt_of(&h, &mut sub, turn()).await;
    wait_for_async(Duration::from_secs(5), || async {
        let pins = h.router.pins().await.ok()?;
        pins.iter()
            .any(|pin| pin.last_input_tokens == 1_200)
            .then_some(())
    })
    .await;
    let second = served_attempt_of(&h, &mut sub, turn()).await;
    assert_eq!(second.previous_input_tokens, Some(1_200));
    up.shutdown().await;
}

/// The first answer reports 1,200 prompt tokens, which the pin row keeps. The companion then releases the session's
/// agent, and its next turn comes back well inside the entry's lifetime.
#[tokio::test]
async fn a_released_agents_next_turn_files_the_release_and_a_live_entry_on_its_attempt() {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        json_answer(
            200,
            r#"{"id":"msg_first","type":"message","content":[],"usage":{"input_tokens":1200,"output_tokens":1}}"#,
        ),
    );
    up.push_credential_rule(A, "/v1/messages", ok_with_id("msg_second"));
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let turn = || request_for(KEY, "claude-sonnet-4-5", "s-released");
    served_attempt_of(&h, &mut sub, turn()).await;
    let pin = wait_for_async(Duration::from_secs(5), || async {
        let pins = h.router.pins().await.ok()?;
        pins.into_iter().find(|pin| pin.last_input_tokens == 1_200)
    })
    .await;
    h.router
        .report(phoebis_routing::Report::AgentEnded {
            key_id: pin.key_id,
            session_id: pin.session_id,
            agent_id: pin.agent_id,
        })
        .await;
    let second = served_attempt_of(&h, &mut sub, turn()).await;
    assert_eq!(
        (second.entry_expired, second.agent_released),
        (Some(false), Some(true))
    );
    up.shutdown().await;
}

/// The first answer reports 1,200 prompt tokens, which the pin row keeps. The keepalive then stops the agent's probes,
/// and its next turn files the stop beside an agent that no one released.
#[tokio::test]
async fn a_stopped_agents_next_turn_files_the_stop_and_no_release_on_its_attempt() {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        json_answer(
            200,
            r#"{"id":"msg_first","type":"message","content":[],"usage":{"input_tokens":1200,"output_tokens":1}}"#,
        ),
    );
    up.push_credential_rule(A, "/v1/messages", ok_with_id("msg_second"));
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let turn = || request_for(KEY, "claude-sonnet-4-5", "s-stopped");
    served_attempt_of(&h, &mut sub, turn()).await;
    let pin = wait_for_async(Duration::from_secs(5), || async {
        let pins = h.router.pins().await.ok()?;
        pins.into_iter().find(|pin| pin.last_input_tokens == 1_200)
    })
    .await;
    h.router
        .report(phoebis_routing::Report::KeepaliveStop {
            key_id: pin.key_id,
            session_id: pin.session_id,
            agent_id: pin.agent_id,
            stopped: true,
        })
        .await;
    let second = served_attempt_of(&h, &mut sub, turn()).await;
    assert_eq!(
        (second.agent_released, second.keepalive_stopped),
        (Some(false), Some(true))
    );
    up.shutdown().await;
}

/// The fixture body carries its own cache breakpoints, and the same body stripped of them carries none, which the
/// pool's TTL policy, off by default, adds none to.
#[tokio::test]
async fn the_request_row_keeps_whether_the_body_marked_a_cache_breakpoint() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (marked, _) = served_records_of(
        &h,
        &mut sub,
        request_for(KEY, "claude-sonnet-4-5", "s-marked"),
    )
    .await;
    let mut unmarked = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        &without_markers(body(BodyFixture::Oauth)),
        KEY,
    );
    set_header(&mut unmarked, "x-claude-code-session-id", "s-unmarked");
    let (unmarked, _) = served_records_of(&h, &mut sub, unmarked).await;
    assert_eq!(
        (marked.cache_marker, unmarked.cache_marker),
        (Some(true), Some(false))
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_deltas_empty_list_clears_the_starts_dropped_blocks_on_the_served_attempt_and_a_delta_without_one_keeps_them(
) {
    const START: &str = r#","input_transformations":[{"type":"thinking_dropped","reason":"end_user_binding_mismatch","path":"messages.5"},{"type":"thinking_dropped","reason":"end_user_binding_mismatch","path":"messages.7"}]"#;
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        stream_with_diagnostics("msg_cleared", START, r#","input_transformations":[]"#),
    );
    up.push_credential_rule(
        A,
        "/v1/messages",
        stream_with_diagnostics("msg_kept", START, ""),
    );
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let cleared = served_attempt_of(
        &h,
        &mut sub,
        request_for(KEY, "claude-sonnet-4-5", "s-cleared"),
    )
    .await;
    assert_eq!(
        cleared.input_transformations,
        Some(BTreeMap::new()),
        "the delta's empty list replaces the start's entries"
    );
    let kept = served_attempt_of(
        &h,
        &mut sub,
        request_for(KEY, "claude-sonnet-4-5", "s-kept"),
    )
    .await;
    assert_eq!(
        kept.input_transformations,
        Some(BTreeMap::from([(
            "thinking_dropped.end_user_binding_mismatch".to_string(),
            phoebis_ledger::InputTransformation {
                blocks: 2,
                first_message: 5,
            }
        )])),
        "a delta without the member keeps the start's entries"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_request_whose_account_left_after_its_head_completes_with_the_legs_source() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Stall {
            status: 200,
            headers: vec![],
            events: vec![],
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec {
            cache_diagnostics: true,
            ..Default::default()
        },
        bus,
    )
    .await;
    let app = h.app.clone();
    let stalled = tokio::spawn(async move {
        app.oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
            .await
            .unwrap()
    });
    wait_for(Duration::from_secs(5), || {
        (up.requests().len() == 1).then_some(())
    })
    .await;
    h.store.delete_account("a", "test").unwrap();
    h.router.reload().await.unwrap();
    let resp = stalled.await.unwrap();
    assert_eq!(resp.status(), 503);
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        (
            complete.outcome,
            complete.error_code.as_deref(),
            complete.diagnostics
        ),
        (
            Outcome::Canceled,
            Some("account_canceled"),
            Some(DiagnosticsSource::Router)
        ),
        "the upstream compared the leg's body before the account left"
    );
    up.release();
    up.shutdown().await;
}

#[tokio::test]
async fn refused_and_exhausted_requests_publish_an_observed_event_and_their_completion() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_429_unified(4_600, "five_hour"),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec {
            model_rules: rules(&["claude-sonnet-4-5*", "NOT *"]),
            ..PoolSpec::default()
        },
        bus,
    )
    .await;
    // An unknown key: a row with no key and no pool.
    let resp = h
        .app
        .clone()
        .oneshot(request_for("phoebis-nobody", "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let (events, _) = drain(&mut sub);
    let [Event::RequestObserved(observed), Event::RequestComplete(complete)] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        (
            observed.key_id.as_deref(),
            observed.pool_id.as_deref(),
            observed.model.as_str()
        ),
        (None, None, "")
    );
    assert_eq!(
        (
            complete.outcome,
            complete.status,
            complete.error_code.as_deref(),
            complete.attempt
        ),
        (Outcome::Rejected, 401, Some("auth_unknown"), 0),
        "the status the client received, not an upstream status"
    );
    // A policy 404: a row, no attempt.
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-opus-5", "s1"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 404);
    let (events, _) = drain(&mut sub);
    let [Event::RequestObserved(observed), Event::RequestComplete(complete)] = events.as_slice()
    else {
        panic!("{events:?}")
    };
    assert_eq!(
        (
            observed.key_id.as_deref(),
            observed.canonical_model.as_str()
        ),
        (Some("desktop"), "claude-opus-5")
    );
    assert_eq!(
        (complete.outcome, complete.error_code.as_deref()),
        (Outcome::Rejected, Some("model_not_allowed"))
    );
    // Exhaustion: the one attempt's head, then an exhausted completion.
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s2"))
        .await
        .unwrap();
    assert_eq!(resp.status(), 429);
    let (events, _) = drain(&mut sub);
    assert!(
        matches!(events.last(), Some(Event::RequestComplete(c)) if c.outcome == Outcome::Exhausted && c.error_code.as_deref() == Some("accounts_exhausted") && c.status == 429)
    );
    assert_eq!(events.len(), 4, "observed, selected, head, complete");
    up.shutdown().await;
}

/// The class is derived at admission and the hint headers and the turn origin are read off the request that
/// carries them; none of it gates the request, so the fact reaches the bus whether or not the client sent it.
#[tokio::test]
async fn the_observed_event_carries_the_client_class_the_hint_headers_and_the_turn_origin() {
    use phoebis_profile::fixtures::{
        body as fixture_body, inference_head, BodyFixture, FixtureKind,
    };
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut with_line: serde_json::Value =
        serde_json::from_slice(fixture_body(BodyFixture::Oauth)).unwrap();
    with_line["system"][0]["text"] = serde_json::Value::String(
        "x-anthropic-billing-header: cc_version=2.1.269.517; cc_entrypoint=sdk-cli; \
         cc_turn_origin=human;"
            .into(),
    );
    let native = serde_json::to_vec(&with_line).unwrap();
    let mut req = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        &native,
        KEY,
    );
    set_header(&mut req, "x-claude-code-agent-type", "Explore");
    set_header(&mut req, "x-claude-code-compaction", "auto");
    set_header(&mut req, "x-claude-code-context-compacted", "manual");
    set_header(
        &mut req,
        "x-claude-code-prev-tool-durations",
        "Bash=1200;Read=35;",
    );
    h.app.clone().oneshot(req).await.unwrap();
    let (events, _) = drain(&mut sub);
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(
        observed.client,
        ClientFacts {
            class: "claude-code/sdk-cli".into(),
            agent_type: Some("Explore".into()),
            classifier: None,
            compaction: Some("auto".into()),
            context_compacted: Some("manual".into()),
            prev_tool_ms: Some(1_235),
            request_class: Some("main".into()),
            turn_origin: Some("human".into()),
        }
    );
    let req = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        fixture_body(BodyFixture::Oauth),
        KEY,
    );
    h.app.clone().oneshot(req).await.unwrap();
    let (events, _) = drain(&mut sub);
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(
        observed.client,
        ClientFacts {
            class: "claude-code/sdk-cli".into(),
            request_class: Some("main".into()),
            ..Default::default()
        }
    );
    up.shutdown().await;
}

/// A session's own turn continues no other conversation, so its observed event carries no fork facts.
#[tokio::test]
async fn the_observed_event_carries_no_fork_for_a_sessions_own_turn() {
    use phoebis_profile::fixtures::{inference_head, FixtureKind};
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[api_key("a", A, 0)], PoolSpec::default(), bus).await;
    let plain_body = br#"{"model":"claude-sonnet-4-5","messages":[{"role":"user","content":"hi"}],"metadata":{"user_id":"{\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#;

    let mut with_session =
        request_from_fixture(inference_head(FixtureKind::ApiKey), plain_body, KEY);
    set_header(&mut with_session, "x-claude-code-session-id", "s1");
    h.app.clone().oneshot(with_session).await.unwrap();
    let (events, _) = drain(&mut sub);
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(observed.fork, Fork::default());
    up.shutdown().await;
}

/// The class and the two hash chains the body implies both reach the bus and the router alike; a header-less
/// request selects with neither the class nor `context_compacted`, and a refusal before the body is read
/// publishes neither hash.
#[tokio::test]
async fn the_observation_carries_the_class_and_the_chains_and_a_refusal_carries_the_class_alone() {
    use phoebis_profile::fixtures::{
        body as fixture_body, inference_head, BodyFixture, FixtureKind,
    };
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut req = request_for(KEY, "claude-sonnet-4-5", "s1");
    set_header(&mut req, "x-claude-code-request-class", "main");
    h.app.clone().oneshot(req).await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    let root: serde_json::Value = serde_json::from_slice(fixture_body(BodyFixture::Oauth)).unwrap();
    let chains = phoebis_relay::Chains::read(&root).expect("the fixture body is a JSON object");
    assert_eq!(observed.client.request_class.as_deref(), Some("main"));
    assert_eq!(observed.static_hash.as_deref(), chains.static_hash());
    assert_eq!(observed.boundaries, chains.message_boundaries);
    let pins = h.router.pins().await.unwrap();
    assert_eq!(
        (pins[0].static_hash.as_deref(), pins[0].tail_hash.as_deref()),
        (chains.static_hash(), chains.tail_hash()),
        "the fresh pin's hashes are the request's"
    );

    // The class reaches the router: an auxiliary turn on the same session, with a body whose messages differ
    // but whose tools and system stay put, is untouched rather than judged cold on the matching static hash.
    // Without `request_class` reaching `SelectRequest`, the equal static hash alone would read as a restart and
    // restamp the pin to this body's own hashes.
    let mut auxiliary_body: serde_json::Value = root.clone();
    auxiliary_body["messages"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({"role": "user", "content": "a second, unrelated turn"}));
    let auxiliary_native = serde_json::to_vec(&auxiliary_body).unwrap();
    let mut auxiliary_req = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        &auxiliary_native,
        KEY,
    );
    set_header(&mut auxiliary_req, "x-claude-code-session-id", "s1");
    set_header(
        &mut auxiliary_req,
        "x-claude-code-request-class",
        "auxiliary",
    );
    h.app.clone().oneshot(auxiliary_req).await.unwrap();
    let _ = drain_until_complete(&mut sub).await;
    let pins = h.router.pins().await.unwrap();
    assert_eq!(
        (pins[0].static_hash.as_deref(), pins[0].tail_hash.as_deref()),
        (chains.static_hash(), chains.tail_hash()),
        "an auxiliary turn is untouched, so the pin keeps the first request's hashes"
    );

    // The compacted flag reaches the router: a request naming it is cold and restamps the pin to its own
    // hashes, whatever the static hash says. This body continues the pin's own tail (it is the auxiliary
    // request's body, unchanged), and a cold verdict stamps the refresh and the hashes that the continuation
    // fallback's own `Refresh` stamps, so the verdict the decision names is what proves the flag was read.
    let mut decisions = h.router.subscribe_events();
    let compacted_root = auxiliary_body;
    let compacted_chains =
        phoebis_relay::Chains::read(&compacted_root).expect("the body is a JSON object");
    let compacted_native = serde_json::to_vec(&compacted_root).unwrap();
    let mut compacted_req = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        &compacted_native,
        KEY,
    );
    set_header(&mut compacted_req, "x-claude-code-session-id", "s1");
    set_header(
        &mut compacted_req,
        "x-claude-code-context-compacted",
        "manual",
    );
    let compacted_resp = h.app.clone().oneshot(compacted_req).await.unwrap();
    let compacted_id = outcome(&compacted_resp).request_id;
    let _ = drain_until_complete(&mut sub).await;
    let pins = h.router.pins().await.unwrap();
    assert_eq!(
        (pins[0].static_hash.as_deref(), pins[0].tail_hash.as_deref()),
        (compacted_chains.static_hash(), compacted_chains.tail_hash()),
        "a compacted request restamps the pin to its own hashes"
    );
    let seen = router_events_until(&mut decisions, |event| {
        matches!(event, RouterEvent::Decision { record, .. } if record.request.request_id == compacted_id)
    })
    .await;
    assert_eq!(
        decisions_of(&seen, &compacted_id)
            .iter()
            .map(|(_, record)| record.pin.as_ref().map(|pin| (pin.warmth, pin.warmth_cause)))
            .collect::<Vec<_>>(),
        vec![Some((
            Some(Warmth::Cold.as_str()),
            Some(WarmthCause::Compacted.as_str())
        ))],
        "the decision reads the pin cold on the compacted flag, where the continuation fallback reads it refreshed"
    );
    assert_eq!(
        pins[0].last_refresh_at, NOW,
        "the cold request rewrites the prefix, so it stamps the refresh at the clock"
    );

    // Without the compacted header: the request carries the class the client always sends and no compacted fact.
    let req = request_for(KEY, "claude-sonnet-4-5", "s2");
    h.app.clone().oneshot(req).await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(observed.client.request_class.as_deref(), Some("main"));
    assert_eq!(observed.client.context_compacted, None);

    // A refusal before the body is read reads the class off the head alone and carries no chain.
    let refused = request_for("phoebis-nobody", "claude-sonnet-4-5", "s3");
    h.app.clone().oneshot(refused).await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(observed.client.request_class.as_deref(), Some("main"));
    assert_eq!(observed.static_hash, None);
    assert!(observed.boundaries.is_empty());
    up.shutdown().await;
}

#[tokio::test]
async fn a_rejection_body_that_cannot_be_read_still_completes_the_request() {
    // A 429 whose body never arrives: the drain times out and the relay answers its own 502.
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Stall {
            status: 429,
            headers: vec![],
            events: vec![],
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus_limits(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec::default(),
        bus,
        Limits {
            idle_timeout: Duration::from_millis(200),
            ..default_limits()
        },
    )
    .await;
    let resp = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(
        (
            resp.status().as_u16(),
            resp.headers()["x-phoebis-error-code"].to_str().unwrap()
        ),
        (502, "upstream_stalled")
    );
    let (events, _) = drain_until_complete(&mut sub).await;
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            Event::RequestObserved(_) => "observed",
            Event::AccountSelected(_) => "selected",
            Event::ResponseHead(_) => "head",
            Event::RequestComplete(_) => "complete",
            Event::ResponseChunk(_) => "chunk",
            Event::FeatureCall(_) => "feature_call",
        })
        .collect();
    assert_eq!(
        kinds,
        ["observed", "selected", "complete"],
        "no head was classified, so none is published; the early exit of respond still completes"
    );
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        (
            complete.attempt,
            complete.status,
            complete.error_code.as_deref(),
            complete.outcome
        ),
        (1, 502, Some("stream_stalled"), Outcome::Failed)
    );
    up.release();
    up.shutdown().await;
}

/// A 502 or a 503 is forwarded by the body task, so its code comes from the copy that task keeps.
#[tokio::test]
async fn a_forwarded_failure_completes_with_the_upstreams_error_type_or_upstream_and_its_status() {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        json_answer(
            503,
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
        ),
    );
    up.push_credential_rule(
        A,
        "/v1/messages",
        Respond::Json {
            status: 502,
            headers: vec![("Content-Type".into(), "text/html".into())],
            body: b"<html><body><h1>502 Bad Gateway</h1></body></html>".to_vec(),
        },
    );
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (status, complete) =
        completion_of(&h, &mut sub, request_for(KEY, "claude-sonnet-4-5", "s1")).await;
    assert_eq!(
        (status, complete.outcome, complete.error_code.as_deref()),
        (503, Outcome::Failed, Some("overloaded_error"))
    );
    let (status, complete) =
        completion_of(&h, &mut sub, request_for(KEY, "claude-sonnet-4-5", "s2")).await;
    assert_eq!(
        (status, complete.outcome, complete.error_code.as_deref()),
        (502, Outcome::Failed, Some("upstream_502")),
        "a page that is no JSON names no type"
    );
    up.shutdown().await;
}

/// The code becomes a key of the Analytics `errors` map and a value of the Requests filter, so a type with a space
/// files the fallback.
#[tokio::test]
async fn a_forwarded_error_type_that_is_no_filed_word_completes_with_upstream_and_its_status() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_answer(
            503,
            r#"{"type":"error","error":{"type":"overloaded error","message":"busy"}}"#,
        ),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (status, complete) =
        completion_of(&h, &mut sub, request_for(KEY, "claude-sonnet-4-5", "s1")).await;
    assert_eq!(
        (status, complete.outcome, complete.error_code.as_deref()),
        (503, Outcome::Failed, Some("upstream_503"))
    );
    up.shutdown().await;
}

/// Chunks keep the drop-and-count behavior a subscriber that never reads cannot hold up; the completion is a
/// fact rather than a chunk, so it waits for the room the same subscriber has to give back before the stream
/// the client reads can close.
#[tokio::test]
async fn a_subscriber_that_never_reads_drops_chunks_but_the_completion_waits_for_room() {
    let events: Vec<SseEvent> = std::iter::once(ev("message_start", r#"{"type":"message_start","message":{"usage":{"input_tokens":1}}}"#))
        .chain((0..4_096).map(|i| ev("content_block_delta", &format!(r#"{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"{i}"}}}}"#))))
        .chain(std::iter::once(ev("message_stop", r#"{"type":"message_stop"}"#)))
        .collect();
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        // One flushed write per event, so each reaches the relay as its own read and its own chunk.
        respond: Respond::Sse {
            status: 200,
            headers: vec![],
            events: events.clone(),
            delay_between: Duration::from_millis(1),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut reader = bus.subscribe("reader", Delivery::Durable);
    let mut sleeper = bus.subscribe("sleeper", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut request = tokio::spawn(async move {
        let resp = h.app.clone().oneshot(stream_request(KEY)).await.unwrap();
        resp.into_body().collect().await.unwrap().to_bytes()
    });
    // `publish_fact` walks the slots in subscribe order and awaits each, so the completion fact reaches the reader
    // before the publisher waits on the sleeper, and every chunk went by before the completion: the drop count is
    // settled the moment the reader holds the completion, with nothing slept. The wait is the stream's own length,
    // its 4,097 one-millisecond gaps, which the drop needs to overfill the queue.
    tokio::time::timeout(Duration::from_secs(60), up.written(0))
        .await
        .expect("the stream's response is written whole");
    drain_until_complete(&mut reader).await;
    let dropped = sleeper.stats.dropped.load(Ordering::SeqCst);
    assert!(dropped > 0, "the queue filled and dropped");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut request)
            .await
            .is_err(),
        "the completion waits for a subscriber that has given back no room"
    );
    while sleeper.events.try_recv().is_ok() {}
    let body = tokio::time::timeout(Duration::from_secs(5), request)
        .await
        .expect("the completion lands once the sleeper's queue has room")
        .unwrap();
    let expected: String = events
        .iter()
        .map(|e| format!("event: {}\ndata: {}\n\n", e.event, e.data))
        .collect();
    assert_eq!(
        body.as_ref(),
        expected.as_bytes(),
        "the client got every byte"
    );
    up.shutdown().await;
}

/// A chunk of no request under test, which takes a place in a queue ahead of the request's facts.
fn filler(index: u32) -> Event {
    Event::ResponseChunk(ResponseChunk {
        request_id: "filler".into(),
        attempt: 1,
        index,
        body: bytes::Bytes::new(),
        phase: None,
    })
}

/// The first event that `sub` reads and `pick` takes, each read bounded. A best-effort subscriber behind the durable
/// one reads a fact while the relay still waits on that fact's durable send.
async fn next_read<T>(sub: &mut Subscriber, pick: impl Fn(Event) -> Option<T>) -> T {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(2), sub.events.recv())
            .await
            .expect("the best-effort subscriber reads the fact while its durable send waits")
            .expect("the bus stays open");
        if let Some(picked) = pick(event) {
            return picked;
        }
    }
}

/// The events of `request_id` that `sub` reads, in order, up to its completion and past the queue's other events. A
/// read that waits past its bound ends the list, so a fact that never lands shows as a short list.
async fn request_events(sub: &mut Subscriber, request_id: &str) -> Vec<Event> {
    let mut events = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_secs(2), sub.events.recv()).await
    {
        if event.request_id() != request_id {
            continue;
        }
        let complete = matches!(event, Event::RequestComplete(_));
        events.push(event);
        if complete {
            break;
        }
    }
    events
}

/// The kind of each lifecycle event, in order.
fn kinds(events: &[Event]) -> Vec<&'static str> {
    events
        .iter()
        .map(|event| match event {
            Event::RequestObserved(_) => "observed",
            Event::AccountSelected(_) => "selected",
            Event::ResponseHead(_) => "head",
            Event::RequestComplete(_) => "complete",
            _ => "other",
        })
        .collect()
}

/// The durable queue is full when the request's first fact goes out, and the caller leaves while that fact waits for
/// room.
#[tokio::test]
async fn a_request_whose_caller_leaves_while_the_durable_queue_is_full_still_files_its_observed_fact_ahead_of_its_completion(
) {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut durable = bus.subscribe("durable", Delivery::Durable);
    for index in 0..phoebis_bus::QUEUE_DEPTH as u32 {
        bus.publish(filler(index));
    }
    let mut signal = bus.subscribe("signal", Delivery::BestEffort);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let app = h.app.clone();
    let request = tokio::spawn(async move {
        app.oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
            .await
            .unwrap()
    });
    let request_id = next_read(&mut signal, |event| match event {
        Event::RequestObserved(observed) => Some(observed.request_id),
        _ => None,
    })
    .await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert_eq!(
        kinds(&request_events(&mut durable, &request_id).await),
        ["observed", "complete"],
        "the observed fact lands once the queue has room, and the completion behind it"
    );
    up.shutdown().await;
}

/// The durable queue takes the request's observed fact and is full at its selection, and the caller leaves while the
/// selection waits for room.
#[tokio::test]
async fn a_caller_that_leaves_while_the_selection_waits_completes_on_the_selections_attempt() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut durable = bus.subscribe("durable", Delivery::Durable);
    for index in 0..phoebis_bus::QUEUE_DEPTH as u32 - 1 {
        bus.publish(filler(index));
    }
    let mut signal = bus.subscribe("signal", Delivery::BestEffort);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let app = h.app.clone();
    let request = tokio::spawn(async move {
        app.oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
            .await
            .unwrap()
    });
    let request_id = next_read(&mut signal, |event| match event {
        Event::AccountSelected(selected) => Some(selected.request_id),
        _ => None,
    })
    .await;
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    let events = request_events(&mut durable, &request_id).await;
    let [Event::RequestObserved(_), Event::AccountSelected(_), Event::RequestComplete(complete)] =
        events.as_slice()
    else {
        panic!(
            "the observed fact, the selection and the completion, in order: {:?}",
            kinds(&events)
        );
    };
    assert_eq!(
        (complete.attempt, complete.account_id.as_deref()),
        (1, Some("a")),
        "the completion names the attempt that the selection opened"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_buffered_body_that_does_not_decode_answers_502_upstream_undecodable_and_publishes_no_chunk(
) {
    // A rejection that names a coding its body does not use, to a caller that reads that coding: the relay decodes
    // every coded answer, so the body fails before any byte of it reaches the caller.
    let rejection = br#"{"type":"error","error":{"type":"rate_limit_error","message":"limit"}}"#;
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json {
            status: 429,
            headers: vec![("content-encoding".into(), "gzip".into())],
            body: rejection.to_vec(),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    // A non-portable request keeps its account, so the rejection is forwarded instead of failing over.
    let mut req = non_portable_request(KEY, "s1");
    set_header(&mut req, "accept-encoding", "gzip");
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(
        (
            resp.status().as_u16(),
            resp.headers()["x-phoebis-error-code"].to_str().unwrap()
        ),
        (502, "upstream_undecodable")
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(
        !body
            .windows(rejection.len())
            .any(|window| window == rejection),
        "the rejection's bytes never reach the caller"
    );
    let (events, chunks) = drain_until_complete(&mut sub).await;
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            Event::RequestObserved(_) => "observed",
            Event::AccountSelected(_) => "selected",
            Event::ResponseHead(_) => "head",
            Event::RequestComplete(_) => "complete",
            Event::ResponseChunk(_) => "chunk",
            Event::FeatureCall(_) => "feature_call",
        })
        .collect();
    assert_eq!(kinds, ["observed", "selected", "head", "complete"]);
    assert!(
        chunks.is_empty(),
        "a body that will not decode is published as nothing"
    );
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert!(complete.usage.is_none());
    assert_eq!(
        (
            complete.status,
            complete.outcome,
            complete.error_code.as_deref()
        ),
        (502, Outcome::Failed, Some("stream_undecodable"))
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_stream_that_does_not_decode_ends_the_callers_body_in_an_error_publishes_no_chunk_and_still_completes(
) {
    // The head names a coding the body does not use, and the caller reads that coding: the relay decodes every coded
    // answer, so the body fails at its first piece with no byte forwarded.
    let sse = vec![
        ev(
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":9}}}"#,
        ),
        ev(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ),
        ev("message_stop", r#"{"type":"message_stop"}"#),
    ];
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Sse {
            status: 200,
            headers: vec![("content-encoding".into(), "gzip".into())],
            events: sse.clone(),
            delay_between: Duration::from_millis(2),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut req = stream_request(KEY);
    set_header(&mut req, "accept-encoding", "gzip");
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert!(
        resp.into_body().collect().await.is_err(),
        "the body ends in an error at the piece that does not decode"
    );
    let (events, chunks) = drain_until_complete(&mut sub).await;
    let kinds: Vec<&str> = events
        .iter()
        .map(|e| match e {
            Event::RequestObserved(_) => "observed",
            Event::AccountSelected(_) => "selected",
            Event::ResponseHead(_) => "head",
            Event::RequestComplete(_) => "complete",
            Event::ResponseChunk(_) => "chunk",
            Event::FeatureCall(_) => "feature_call",
        })
        .collect();
    assert_eq!(kinds, ["observed", "selected", "head", "complete"]);
    assert!(
        chunks.is_empty(),
        "not one piece decoded, so not one chunk is published"
    );
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert!(complete.usage.is_none());
    assert_eq!(
        (
            complete.outcome,
            complete.error_code.as_deref(),
            complete.response_bytes
        ),
        (Outcome::Incomplete, Some("stream_undecodable"), Some(0)),
        "the committed answer ended short, and the caller received no byte of it"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_coded_chunk_past_the_decoded_bound_ends_the_callers_body_in_an_error_and_leaves_no_chunk_on_the_bus(
) {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&vec![0u8; 8 << 20]).unwrap();
    let bomb = encoder.finish().unwrap();
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![
                ("content-encoding".into(), "gzip".into()),
                ("content-type".into(), "text/event-stream".into()),
            ],
            body: bomb.clone(),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let mut req = request_for(KEY, "claude-sonnet-4-5", "s1");
    set_header(&mut req, "accept-encoding", "gzip");
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(
        resp.headers()
            .get("content-encoding")
            .map(|v| v.to_str().unwrap()),
        None,
        "decoded although the caller reads gzip"
    );
    assert!(
        resp.into_body().collect().await.is_err(),
        "the body ended in an error rather than a multi-megabyte chunk"
    );
    let (events, chunks) = drain_until_complete(&mut sub).await;
    assert!(
        chunks.is_empty(),
        "the expansion past the bound reaches no chunk"
    );
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!()
    };
    assert_eq!(
        (complete.outcome, complete.error_code.as_deref()),
        (Outcome::Incomplete, Some("stream_cut"))
    );
    up.shutdown().await;
}

/// The probe path authenticates by key id through an extension nothing on the socket can set, and publishes the
/// request as a keepalive probe: the ledger's `kind = probe` and the engine's own-probe filter both read that.
#[tokio::test]
async fn a_probe_is_authenticated_by_key_id_and_published_under_origin_keepalive() {
    use phoebis_profile::fixtures::{body as fixture_body, BodyFixture};
    let body_oauth = fixture_body(BodyFixture::Oauth);
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json { status: 200, headers: vec![], body: br#"{"id":"msg_p","type":"message","content":[],"usage":{"input_tokens":0,"cache_read_input_tokens":2000,"output_tokens":0}}"#.to_vec() },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    pin_session(&h, "s1", "main", "claude-sonnet-4-5").await;
    // No credential header at all: the engine holds the key's id, never its secret.
    let mut req = request_for(KEY, "claude-sonnet-4-5", "s1");
    req.headers_mut().remove("authorization");
    req.extensions_mut().remove::<phoebis_relay::OriginalHead>();
    let resp = h
        .relay
        .probe(
            marker(
                &h,
                "desktop",
                h.store.api_key("desktop").unwrap().unwrap().created_at,
                "a",
            ),
            req,
        )
        .await;
    assert_eq!(resp.status(), 200);
    let out = outcome(&resp);
    assert_eq!(
        (
            out.key_id.as_deref(),
            out.account_id.as_str(),
            out.session_id.as_deref()
        ),
        (Some("desktop"), "a", Some("s1"))
    );
    let _ = resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Event::RequestObserved(observed) = &events[0] else {
        panic!("{events:?}")
    };
    assert_eq!(
        (observed.origin, observed.kind, observed.key_id.as_deref()),
        (
            phoebis_bus::Origin::Keepalive,
            phoebis_bus::Kind::Probe,
            Some("desktop")
        )
    );
    let Event::AccountSelected(selected) = &events[1] else {
        panic!("{events:?}")
    };
    assert!(
        selected.selection.is_none(),
        "a probe replays a recipe rather than making its own placement"
    );
    let sent = up.requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].credential(),
        Some(A),
        "the account's own credential went upstream"
    );
    let names: Vec<&str> = sent[0].headers.iter().map(|(n, _)| n.as_str()).collect();
    let version = names
        .iter()
        .position(|n| n.eq_ignore_ascii_case("anthropic-version"))
        .unwrap();
    assert!(
        names[version + 1].eq_ignore_ascii_case("authorization"),
        "no recorded head, so the credential lands after anthropic-version: {names:?}"
    );
    // An unknown, revoked, or disabled id is the relay's 401 with nothing sent upstream.
    let probe = |key: &str| marker(&h, key, 0, "a");
    let refused = h
        .relay
        .probe(probe("nobody"), request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await;
    assert_eq!(refused.status(), 401);
    assert_eq!(refused.headers()["x-phoebis-error-code"], "auth_unknown");
    h.store.revoke_api_key("desktop", NOW, "test").unwrap();
    h.router.reload().await.unwrap();
    assert_eq!(
        h.relay
            .probe(
                probe("desktop"),
                request_for(KEY, "claude-sonnet-4-5", "s1")
            )
            .await
            .status(),
        401
    );
    assert_eq!(up.requests().len(), 1);
    // Nothing on the socket can set the extension: a request through the router with a bogus bearer and no
    // secret is refused, whatever it claims.
    let served = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = served.local_addr().unwrap();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    tokio::spawn(phoebis_relay::serve(
        served,
        h.relay.clone(),
        axum::Router::new(),
        stop_rx,
        phoebis_relay::ListenLimits {
            drain_timeout: Duration::from_secs(30),
            header_read_timeout: Duration::from_secs(30),
            max_connections: 64,
        },
        None,
    ));
    let client = reqwest::Client::new();
    let resp = client
        .post(format!("http://{addr}/v1/messages"))
        .header("authorization", "Bearer phoebis-not-a-key")
        .header("content-type", "application/json")
        .body(body_oauth.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(
        resp.status(),
        401,
        "an extension set in process is not something the wire can carry"
    );
    let _ = stop.send(true);
    up.shutdown().await;
}

/// A probe carries the generation of the key its recipe was retained under; a key created again under the
/// same id is another key, so the old recipe's probe is refused before anything goes upstream.
#[tokio::test]
async fn a_probe_from_an_earlier_generation_of_a_reused_id_is_refused_before_anything_goes_upstream(
) {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let h = harness(&up, &[oauth("a", A, 0)], PoolSpec::default()).await;
    pin_session(&h, "s1", "main", "claude-sonnet-4-5").await;
    let live = h.store.api_key("desktop").unwrap().unwrap().created_at;
    let probe = |generation: i64| marker(&h, "desktop", generation, "a");
    let refused = h
        .relay
        .probe(probe(live - 1), request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await;
    assert_eq!(refused.status(), 401);
    assert_eq!(refused.headers()["x-phoebis-error-code"], "auth_unknown");
    assert!(
        up.requests().is_empty(),
        "nothing reached the upstream under the replacement"
    );
    let served = h
        .relay
        .probe(probe(live), request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await;
    assert_eq!(
        served.status(),
        200,
        "the recipe's own generation is served"
    );
    up.shutdown().await;
}

/// A 429 on the account a probe's pin names records the account's cooldown and hands the router no pin, so the
/// probe's next selection answers the pinned member's cooldown rather than placing the probe on the sibling, and the
/// session's next real request is the one that moves.
#[tokio::test]
async fn a_probe_rate_limited_on_its_pinned_account_answers_the_cooldown_and_moves_no_pin() {
    let up = FakeUpstream::start_tls_for(
        vec![Rule {
            path_prefix: "/v1/messages".into(),
            respond: json_200(),
        }],
        &["api.anthropic.com"],
    )
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[
            api_key("a", "sk-ant-api03-AAAA", 0),
            oauth("o", "sk-ant-oat01-OOOO", 1),
        ],
        PoolSpec::default(),
        bus,
    )
    .await;
    let real = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(outcome(&real).account_id, "a", "the session pins on a");
    real.into_body().collect().await.unwrap();
    drain_until_complete(&mut sub).await;
    up.add_credential_rule(
        "sk-ant-api03-AAAA",
        "/v1/messages",
        json_429_unified(4_600, "five_hour"),
    );

    let resp = h
        .relay
        .probe(
            marker(
                &h,
                "desktop",
                h.store.api_key("desktop").unwrap().unwrap().created_at,
                "a",
            ),
            request_for(KEY, "claude-sonnet-4-5", "s1"),
        )
        .await;
    // An API key's 429 names no wait its kind reads, so the cooldown runs the harness's 60 second fallback and the
    // classifier's one second margin.
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
    };
    assert_eq!(
        (
            resp.status().as_u16(),
            header("x-phoebis-error-code").as_deref(),
            header("retry-after").as_deref(),
            outcome(&resp).obstacle,
        ),
        (
            429,
            Some("accounts_exhausted"),
            Some("61"),
            Some(ProbeObstacle::Cooldown)
        ),
        "the probe is answered on its pin's cooldown while o could serve it"
    );
    resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!("last event: {:?}", events.last())
    };
    assert_eq!(complete.outcome, Outcome::Rejected);
    assert_eq!(
        credentials_seen(&up),
        vec![
            "sk-ant-api03-AAAA".to_string(),
            "sk-ant-api03-AAAA".to_string()
        ],
        "the real request and the probe reached a alone"
    );
    let next = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(
        outcome(&next).account_id,
        "o",
        "the session's next real request moves off the cooled pin"
    );
    up.shutdown().await;
}

/// A probe held on its pinned member's pause answers the probe alone while a sibling could serve: the relay hands
/// the keepalive the obstacle, and the completion reads rejected rather than exhausted, so the gauge's pool exhaustion
/// condition, which reads only an exhausted completion, does not hold for a pool that can still serve.
#[tokio::test]
async fn a_probe_held_on_its_pinned_members_pause_completes_rejected_beside_a_sibling_that_can_serve(
) {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(
        &up,
        &[
            api_key("a", "sk-ant-api03-AAAA", 0),
            api_key("b", "sk-ant-api03-BBBB", 1),
        ],
        PoolSpec::default(),
        bus,
    )
    .await;
    let real = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(outcome(&real).account_id, "a", "the session pins on a");
    real.into_body().collect().await.unwrap();
    drain_until_complete(&mut sub).await;
    h.store.set_enabled("a", false, "test").unwrap();
    h.router.reload().await.unwrap();

    let resp = h
        .relay
        .probe(
            marker(
                &h,
                "desktop",
                h.store.api_key("desktop").unwrap().unwrap().created_at,
                "a",
            ),
            request_for(KEY, "claude-sonnet-4-5", "s1"),
        )
        .await;
    assert_eq!(
        (
            resp.status().as_u16(),
            resp.headers()["x-phoebis-error-code"].to_str().unwrap(),
            outcome(&resp).obstacle,
        ),
        (503, "accounts_unavailable", Some(ProbeObstacle::Operator)),
        "the probe is answered on its pin's pause, with the obstacle for the keepalive"
    );
    resp.into_body().collect().await.unwrap();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events.last() else {
        panic!("last event: {:?}", events.last())
    };
    assert_eq!(
        complete.outcome,
        Outcome::Rejected,
        "a held pin is no exhaustion of a pool whose sibling can serve"
    );
    assert_eq!(
        credentials_seen(&up),
        vec!["sk-ant-api03-AAAA".to_string()],
        "the probe never reached b"
    );
    up.shutdown().await;
}

/// A probe whose recipe was answered on another holder than the one its session's pin stands on meets the moved pin at
/// its own selection, so nothing replays its prompt cold on the pin's account.
#[tokio::test]
async fn a_probe_that_names_another_holder_than_its_pins_is_answered_pin_moved_and_reaches_no_upstream(
) {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_200(),
    }])
    .await;
    let h = harness(
        &up,
        &[
            api_key("a", "sk-ant-api03-AAAA", 0),
            api_key("b", "sk-ant-api03-BBBB", 1),
        ],
        PoolSpec::default(),
    )
    .await;
    let real = h
        .app
        .clone()
        .oneshot(request_for(KEY, "claude-sonnet-4-5", "s1"))
        .await
        .unwrap();
    assert_eq!(outcome(&real).account_id, "a", "the session pins on a");
    real.into_body().collect().await.unwrap();

    let resp = h
        .relay
        .probe(
            marker(
                &h,
                "desktop",
                h.store.api_key("desktop").unwrap().unwrap().created_at,
                "b",
            ),
            request_for(KEY, "claude-sonnet-4-5", "s1"),
        )
        .await;
    assert_eq!(
        (
            resp.status().as_u16(),
            resp.headers()["x-phoebis-error-code"].to_str().unwrap(),
            outcome(&resp).obstacle,
        ),
        (503, "accounts_unavailable", Some(ProbeObstacle::PinMoved)),
        "the probe is answered on the moved pin"
    );
    resp.into_body().collect().await.unwrap();
    assert_eq!(
        up.requests().len(),
        1,
        "the real request alone reached the upstream"
    );
    up.shutdown().await;
}

/// The keepalive reads a probe's relay outcome for the relay's own words, so the upstream's word for a forwarded
/// rejection stays on the completion.
#[tokio::test]
async fn a_probe_answered_a_forwarded_rejection_reads_no_code_on_its_relay_outcome() {
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: json_answer(
            400,
            r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#,
        ),
    }])
    .await;
    let h = harness(&up, &[oauth("a", A, 0)], PoolSpec::default()).await;
    pin_session(&h, "s1", "main", "claude-sonnet-4-5").await;
    let resp = h
        .relay
        .probe(
            marker(
                &h,
                "desktop",
                h.store.api_key("desktop").unwrap().unwrap().created_at,
                "a",
            ),
            request_for(KEY, "claude-sonnet-4-5", "s1"),
        )
        .await;
    assert_eq!(
        (resp.status().as_u16(), outcome(&resp).error_code),
        (400, None)
    );
    up.shutdown().await;
}

/// A streamed answer written at the 1-hour tier: the start names the split, the final delta repeats the write as one
/// total with no tier, and the completion keeps the split rather than filing the total as a second write.
#[tokio::test]
async fn a_deltas_bare_write_total_does_not_double_the_starts_split() {
    let events = vec![
        ev(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":2,"cache_read_input_tokens":50363,"cache_creation_input_tokens":11285,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":11285},"output_tokens":1}}}"#,
        ),
        ev(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ),
        ev(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":2,"cache_read_input_tokens":50363,"cache_creation_input_tokens":11285,"output_tokens":90}}"#,
        ),
        ev("message_stop", r#"{"type":"message_stop"}"#),
    ];
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Sse {
            status: 200,
            headers: vec![],
            events,
            delay_between: Duration::from_millis(2),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let resp = h.app.clone().oneshot(stream_request(KEY)).await.unwrap();
    assert_eq!(resp.status(), 200);
    let _ = resp.into_body().collect().await.unwrap().to_bytes();
    let (events, _) = drain_until_complete(&mut sub).await;
    let Some(Event::RequestComplete(complete)) = events
        .iter()
        .find(|e| matches!(e, Event::RequestComplete(_)))
    else {
        panic!("no completion")
    };
    let usage = complete.usage.as_ref().unwrap();
    assert_eq!(
        (
            usage.input_tokens,
            usage.cache_read_tokens,
            usage.cache_write_5m_tokens,
            usage.cache_write_1h_tokens,
            usage.output_tokens
        ),
        (Some(2), Some(50_363), Some(0), Some(11_285), Some(90)),
        "the 1-hour write is not copied into the 5-minute column"
    );
    up.shutdown().await;
}

/// A streamed answer of two turns that wrote cache, with a turn between them that wrote none: the start carries the
/// first turn's 1-hour split, and the delta the bare total of both writes with the answer's three turns listed. The
/// attempt reads each turn's write under its own tier, the middle turn adding nothing to either.
#[tokio::test]
async fn a_streamed_answer_of_two_message_turns_counts_each_turns_cache_write_under_its_own_tier() {
    let events = vec![
        ev(
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":2,"cache_read_input_tokens":0,"cache_creation_input_tokens":1180,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1180},"output_tokens":1}}}"#,
        ),
        ev(
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ),
        ev(
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":6,"cache_read_input_tokens":2360,"cache_creation_input_tokens":2385,"output_tokens":90,"iterations":[{"type":"message","input_tokens":2,"output_tokens":30,"cache_read_input_tokens":0,"cache_creation_input_tokens":1180,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1180},"model":null},{"type":"message","input_tokens":2,"output_tokens":30,"cache_read_input_tokens":1180,"cache_creation_input_tokens":0,"cache_creation":null,"model":null},{"type":"message","input_tokens":2,"output_tokens":30,"cache_read_input_tokens":1180,"cache_creation_input_tokens":1205,"cache_creation":{"ephemeral_5m_input_tokens":1205,"ephemeral_1h_input_tokens":0},"model":null}]}}"#,
        ),
        ev("message_stop", r#"{"type":"message_stop"}"#),
    ];
    let up = FakeUpstream::start(vec![Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Sse {
            status: 200,
            headers: vec![],
            events,
            delay_between: Duration::from_millis(2),
        },
    }])
    .await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (status, complete) = completion_of(&h, &mut sub, stream_request(KEY)).await;
    assert_eq!(status, 200);
    let usage = complete.usage.as_ref().unwrap();
    assert_eq!(
        (usage.cache_write_5m_tokens, usage.cache_write_1h_tokens),
        (Some(1_205), Some(1_180)),
        "the third turn's write is a 5-minute one and the first turn's a 1-hour one"
    );
    up.shutdown().await;
}

/// An answer whose executor turn is followed by one turn of an advisor's model, whose write holds no split: the
/// advisor's turn is carried at its place in the list with its own counts, its write filed as a 5-minute one, and the
/// executor's counts read the usage block's own members.
#[tokio::test]
async fn an_answer_with_an_advisor_entry_of_another_model_carries_that_entry_beside_the_executors_own_counts(
) {
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        json_answer(
            200,
            r#"{"id":"msg_1","type":"message","model":"claude-sonnet-4-5","stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":120,"cache_read_input_tokens":4000,"cache_creation_input_tokens":600,"cache_creation":{"ephemeral_5m_input_tokens":600,"ephemeral_1h_input_tokens":0},"iterations":[{"type":"message","input_tokens":3,"output_tokens":120,"cache_read_input_tokens":4000,"cache_creation_input_tokens":600,"cache_creation":{"ephemeral_5m_input_tokens":600,"ephemeral_1h_input_tokens":0},"model":null},{"type":"advisor_message","model":"claude-fable-5-2","input_tokens":40,"output_tokens":250,"cache_read_input_tokens":3500,"cache_creation_input_tokens":700,"cache_creation":null}]}}"#,
        ),
    );
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (status, complete) = completion_of(
        &h,
        &mut sub,
        request_for(KEY, "claude-sonnet-4-5", "s-advisor"),
    )
    .await;
    assert_eq!(status, 200);
    let usage = complete.usage.as_ref().unwrap();
    assert_eq!(
        usage.advisor_iterations,
        vec![AdvisorIteration {
            place: 1,
            model: "claude-fable-5-2".into(),
            input_tokens: 40,
            output_tokens: 250,
            cache_read_tokens: 3_500,
            cache_write_5m_tokens: 700,
            cache_write_1h_tokens: 0,
        }]
    );
    assert_eq!(
        (
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage.cache_write_5m_tokens,
            usage.cache_write_1h_tokens
        ),
        (Some(3), Some(120), Some(4_000), Some(600), Some(0)),
        "the advisor's tokens stay out of the executor's counts"
    );
    up.shutdown().await;
}

/// A JSON answer of two turns whose second turn reports a write of 500 tokens with no split: the turns cannot say
/// which tier that write took, so the attempt keeps the split of the usage block, 500 five-minute tokens beside the
/// first turn's 1,180 one-hour tokens.
#[tokio::test]
async fn a_json_answer_whose_second_message_turn_holds_an_unsplit_write_keeps_the_top_level_split()
{
    let up = FakeUpstream::start(vec![]).await;
    up.push_credential_rule(
        A,
        "/v1/messages",
        json_answer(
            200,
            r#"{"id":"msg_1","type":"message","model":"claude-sonnet-4-5","stop_reason":"end_turn","usage":{"input_tokens":4,"output_tokens":50,"cache_read_input_tokens":1180,"cache_creation_input_tokens":1680,"cache_creation":{"ephemeral_5m_input_tokens":500,"ephemeral_1h_input_tokens":1180},"iterations":[{"type":"message","input_tokens":2,"output_tokens":25,"cache_read_input_tokens":0,"cache_creation_input_tokens":1180,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":1180},"model":null},{"type":"message","input_tokens":2,"output_tokens":25,"cache_read_input_tokens":1180,"cache_creation_input_tokens":500,"cache_creation":null,"model":null}]}}"#,
        ),
    );
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &[oauth("a", A, 0)], PoolSpec::default(), bus).await;
    let (status, complete) = completion_of(
        &h,
        &mut sub,
        request_for(KEY, "claude-sonnet-4-5", "s-unsplit"),
    )
    .await;
    assert_eq!(status, 200);
    let usage = complete.usage.as_ref().unwrap();
    assert_eq!(
        (usage.cache_write_5m_tokens, usage.cache_write_1h_tokens),
        (Some(500), Some(1_180))
    );
    up.shutdown().await;
}
