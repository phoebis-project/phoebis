//! A refusal's fallback credit token is spent on the account that issued it: the relay remembers the issuer under the
//! token's digest the moment it reads the refusal, and the selection places the next body carrying the token there.

mod common;

use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Body;
use axum::http::Request;
use bytes::Bytes;
use common::*;
use fake_upstream::{FakeUpstream, RecordedRequest, Respond, SseEvent};
use http_body_util::BodyExt;
use phoebis_bus::{Bus, Delivery, Event};
use phoebis_profile::fixtures::{body, inference_head, BodyFixture, FixtureKind};
use phoebis_routing::{DecisionRecord, FactValue, RouterEvent};
use phoebis_store::{Failover, Identity, NewBundle, Secret};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use tower::ServiceExt;

const A: &str = "sk-ant-oat01-CREDITAA";
const B: &str = "sk-ant-oat01-CREDITBB";
const MESSAGES: &str = "/v1/messages";
const TOKEN: &str = "cred-abc";
/// Past the `retry-after: 1` cooldown and its margin, well inside the hour an entry stands.
const PAST_THE_COOLDOWN_MS: i64 = 2_000;

fn ev(event: &str, data: &str) -> SseEvent {
    SseEvent {
        event: event.into(),
        data: data.into(),
    }
}

const MESSAGE_START: &str =
    r#"{"type":"message_start","message":{"id":"msg_refused","usage":{"input_tokens":1}}}"#;
const MESSAGE_STOP: &str = r#"{"type":"message_stop"}"#;

/// The refusal's `message_delta`, its details carrying the fallback credit token `token`.
fn refusal_delta(token: &str) -> String {
    serde_json::json!({
        "type": "message_delta",
        "delta": {
            "stop_reason": "refusal",
            "stop_sequence": null,
            "stop_details": {
                "type": "refusal",
                "category": "harmful_request",
                "fallback_credit_token": token,
            },
        },
        "usage": {"output_tokens": 0},
    })
    .to_string()
}

/// A refused stream whose upstream body ends after its last event.
fn refusal_stream(token: &str) -> Respond {
    Respond::Sse {
        status: 200,
        headers: vec![],
        events: vec![
            ev("message_start", MESSAGE_START),
            ev("message_delta", &refusal_delta(token)),
            ev("message_stop", MESSAGE_STOP),
        ],
        delay_between: Duration::ZERO,
    }
}

/// A refused stream the fake holds open past `message_stop` until the case releases it. The gate holds after the
/// first chunk, so the one event's data carries the next two events' lines and the chunk renders all three, as an
/// upstream that coalesces events in one chunk sends them, leaving the chunked terminator alone behind the gate.
fn refusal_held_open(token: &str) -> Respond {
    let data = format!(
        "{MESSAGE_START}\n\nevent: message_delta\ndata: {}\n\nevent: message_stop\ndata: {MESSAGE_STOP}",
        refusal_delta(token)
    );
    Respond::SseGated {
        status: 200,
        headers: vec![],
        events: vec![ev("message_start", &data)],
    }
}

/// A refusal answered whole as one JSON document, its details carrying the fallback credit token `token`.
fn refusal_answer(token: &str) -> Respond {
    let answer = serde_json::json!({
        "id": "msg_refused",
        "type": "message",
        "role": "assistant",
        "content": [],
        "stop_reason": "refusal",
        "stop_sequence": null,
        "stop_details": {
            "type": "refusal",
            "category": "harmful_request",
            "fallback_credit_token": token,
        },
        "usage": {"input_tokens": 1, "output_tokens": 0},
    });
    Respond::Json {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: serde_json::to_vec(&answer).expect("a Value always encodes"),
    }
}

/// A rate limit `a` answers once, which fails the first turn over to `b` and cools `a` for its one second.
fn rate_limited() -> Respond {
    Respond::Json {
        status: 429,
        headers: vec![("retry-after".into(), "1".into())],
        body: br#"{"type":"error","error":{"type":"rate_limit_error","message":"Rate limited"}}"#
            .to_vec(),
    }
}

/// `a` and `b` under priority, `a` first: `a` answers its first request with the rate limit and every later one with
/// a plain answer, `b` answers its first with `first_on_b` and every later one with a plain answer.
async fn upstream(first_on_b: Respond) -> FakeUpstream {
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, json_200());
    up.push_credential_rule(A, MESSAGES, rate_limited());
    up.add_credential_rule(B, MESSAGES, json_200());
    up.push_credential_rule(B, MESSAGES, first_on_b);
    up
}

fn accounts() -> [TestAccount; 2] {
    [oauth("a", A, 0), oauth("b", B, 1)]
}

/// No retry in place, so `a`'s one-second rate limit fails the turn over rather than waiting it out on `a`.
fn pool() -> PoolSpec {
    PoolSpec {
        failover: Failover {
            retry_in_place_seconds: 0,
            ..Failover::default()
        },
        ..PoolSpec::default()
    }
}

/// The OAuth fixture's body under `session`, carrying `token` at its top level where one is given.
fn turn(session: &str, token: Option<&str>) -> Request<Body> {
    let mut value: serde_json::Value =
        serde_json::from_slice(body(BodyFixture::Oauth)).expect("the fixture body is valid JSON");
    if let Some(token) = token {
        value["fallback_credit_token"] = serde_json::Value::from(token);
    }
    let bytes = serde_json::to_vec(&value).expect("a Value always encodes");
    let mut req =
        request_from_fixture(inference_head(FixtureKind::OauthNonFirstParty), &bytes, KEY);
    set_header(&mut req, "x-claude-code-session-id", session);
    req
}

/// The account that served `req`, its body read to the end.
async fn served(h: &Harness, req: Request<Body>) -> (String, String) {
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), 200);
    let landed = outcome(&resp);
    tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("the body ends")
        .unwrap();
    (landed.account_id, landed.request_id)
}

fn last_message(up: &FakeUpstream) -> RecordedRequest {
    up.requests()
        .into_iter()
        .rfind(|r| r.line.starts_with("POST /v1/messages"))
        .expect("a message reached the upstream")
}

/// The decision the router recorded for `request_id`, under a five-second bound.
async fn decision(
    events: &mut broadcast::Receiver<RouterEvent>,
    request_id: &str,
) -> DecisionRecord {
    let seen = router_events_until(events, |event| {
        matches!(event, RouterEvent::Decision { record, .. } if record.request.request_id == request_id)
    })
    .await;
    decisions_of(&seen, request_id)
        .pop()
        .expect("the request's decision")
        .1
}

/// The `credit` fact of the walk's `pin` line, with the line's verdict.
fn credit_of(record: &DecisionRecord) -> (&str, Option<&FactValue>) {
    let pin = record
        .walk
        .iter()
        .find(|w| w.step == "pin")
        .expect("every walk records its pin");
    (
        pin.verdict,
        pin.facts
            .iter()
            .find(|f| f.key == "credit")
            .map(|f| &f.value),
    )
}

/// `account`'s `standing` fact on the walk's `eligible` line.
fn standing_of<'a>(record: &'a DecisionRecord, account: &str) -> Option<&'a FactValue> {
    record
        .walk
        .iter()
        .find(|w| w.step == "eligible")
        .expect("every walk records its eligible set")
        .facts
        .iter()
        .find(|f| f.key == "standing" && f.account_id.as_deref() == Some(account))
        .map(|f| &f.value)
}

fn step_past_the_cooldown(h: &Harness) {
    h.clock.fetch_add(PAST_THE_COOLDOWN_MS, Ordering::SeqCst);
}

#[tokio::test]
async fn the_next_body_carrying_a_refusals_credit_token_lands_on_the_issuer_while_the_refusal_is_still_open(
) {
    let up = upstream(refusal_held_open(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    let mut decisions = h.router.subscribe_events();
    let refused = h
        .app
        .clone()
        .oneshot(turn(&fresh_session(), None))
        .await
        .unwrap();
    assert_eq!(
        outcome(&refused).account_id,
        "b",
        "the rate limit failed the turn over to b"
    );
    let mut refusal = refused.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), refusal.frame())
        .await
        .expect("the refusal's events arrive")
        .unwrap()
        .unwrap()
        .into_data()
        .expect("a data frame");
    let text = String::from_utf8_lossy(&first).into_owned();
    assert!(
        text.contains("event: message_stop") && text.contains(TOKEN),
        "the client holds the whole refusal while the upstream body stays open: {text}"
    );
    step_past_the_cooldown(&h);

    let (account, request_id) = served(&h, turn(&fresh_session(), Some(TOKEN))).await;
    assert_eq!(
        account, "b",
        "the body carrying the token lands on its issuer, though a answers again and comes first"
    );
    let sent = last_message(&up);
    assert_eq!(sent.credential(), Some(B));
    let sent_body: serde_json::Value = serde_json::from_slice(&sent.body).unwrap();
    assert_eq!(
        sent_body["fallback_credit_token"], TOKEN,
        "the token goes upstream at the body's top level as the client sent it"
    );
    assert_eq!(
        credit_of(&decision(&mut decisions, &request_id).await),
        ("match", Some(&FactValue::Text("b".into())))
    );

    let (account, request_id) = served(&h, turn(&fresh_session(), Some("cred-unknown"))).await;
    assert_eq!(
        account, "a",
        "a token the store does not hold places as the walk would"
    );
    assert_eq!(
        credit_of(&decision(&mut decisions, &request_id).await).1,
        None
    );

    up.release();
    tokio::time::timeout(Duration::from_secs(5), refusal.collect())
        .await
        .expect("the refusal's body ends once the gate opens")
        .unwrap();
    up.shutdown().await;
}

#[tokio::test]
async fn the_next_body_carrying_a_json_refusals_credit_token_lands_on_the_issuer() {
    let up = upstream(refusal_answer(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    let mut decisions = h.router.subscribe_events();
    assert_eq!(
        served(&h, turn(&fresh_session(), None)).await.0,
        "b",
        "the rate limit failed the turn over to b"
    );
    step_past_the_cooldown(&h);
    let (account, request_id) = served(&h, turn(&fresh_session(), Some(TOKEN))).await;
    assert_eq!(
        account, "b",
        "the whole answer's token lands the next body on its issuer, though a answers again and comes first"
    );
    assert_eq!(
        credit_of(&decision(&mut decisions, &request_id).await),
        ("match", Some(&FactValue::Text("b".into())))
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_credit_token_places_as_today_once_its_issuer_is_created_again_under_its_id() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    let session = fresh_session();
    assert_eq!(served(&h, turn(&session, None)).await.0, "b");
    step_past_the_cooldown(&h);
    assert_eq!(
        served(&h, turn(&fresh_session(), Some(TOKEN))).await.0,
        "b",
        "the credit applies while its issuer stands"
    );
    // A second refusal on b, where the session's pin holds the turn, records the token again.
    up.push_credential_rule(B, MESSAGES, refusal_stream(TOKEN));
    assert_eq!(served(&h, turn(&session, None)).await.0, "b");

    h.store.delete_account("b", "test").unwrap();
    h.store
        .create_account(&test_account_row(&oauth("b", B, 1)), None, NOW, "test")
        .unwrap();
    let row = h.store.account("b").unwrap().expect("b is there again");
    h.store
        .commit_credentials(
            "b",
            row.incarnation,
            row.lifecycle_generation,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(B),
                refresh_token: Some(Secret::new(&format!("{B}-refresh"))),
                issued_at: NOW,
                expires_at: i64::MAX / 2,
                refresh_expires_at: None,
                scopes: "user:inference".into(),
            },
        )
        .unwrap();
    // The delete took the membership with it.
    h.store
        .set_pool_members("main", &[member("a", 0), member("b", 1)], "test")
        .unwrap();
    h.router.reload().await.unwrap();
    assert_eq!(
        h.router.snapshot().account("b").map(|b| b.incarnation),
        Some(2)
    );
    let mut decisions = h.router.subscribe_events();
    let (account, request_id) = served(&h, turn(&fresh_session(), Some(TOKEN))).await;
    assert_eq!(
        account, "a",
        "the holder created again under the id is another account, which the credit does not reach"
    );
    let record = decision(&mut decisions, &request_id).await;
    assert_eq!(credit_of(&record).1, None);
    assert_eq!(
        standing_of(&record, "b"),
        Some(&FactValue::Text("eligible".into())),
        "the holder created again can serve, so its incarnation and not its standing kept the credit off it"
    );
    up.shutdown().await;
}

/// The bus events up to the `n`th completion, under a five-second bound.
async fn events_until_completions(sub: &mut phoebis_bus::Subscriber, n: usize) -> Vec<Event> {
    let give_up = std::time::Instant::now() + Duration::from_secs(5);
    let mut all = Vec::new();
    loop {
        while let Ok(event) = sub.events.try_recv() {
            all.push(event);
        }
        let completions = all
            .iter()
            .filter(|e| matches!(e, Event::RequestComplete(_)))
            .count();
        if completions >= n {
            return all;
        }
        assert!(
            std::time::Instant::now() < give_up,
            "{completions} of {n} completions were published"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// `event` formatted with the two verbatim bodies left out: the relay's in-process copies of the client's and the
/// upstream's bytes, which carry the token as every other byte of them.
fn without_bodies(event: &Event) -> String {
    let mut event = event.clone();
    match &mut event {
        Event::RequestObserved(observed) => observed.body = Bytes::new(),
        Event::ResponseChunk(chunk) => chunk.body = Bytes::new(),
        _ => {}
    }
    format!("{event:?}")
}

/// The refused stream's completion carries the token's digest as `issued_digest` and the next body's observation as
/// `fallback_digest`, the completion's through the stream's merge of its events. The token itself reaches no router
/// event, bus event or record, and the digest no router event and no decision record.
#[tokio::test]
async fn the_credit_digest_rides_the_refusal_and_the_next_body_and_the_token_rides_nothing() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let bus = Bus::new();
    let mut sub = bus.subscribe("test", Delivery::Durable);
    let h = harness_with_bus(&up, &accounts(), pool(), bus).await;
    let mut router_events = h.router.subscribe_events();
    let (refusing, refused_id) = served(&h, turn(&fresh_session(), None)).await;
    assert_eq!(refusing, "b");
    step_past_the_cooldown(&h);
    let (account, request_id) = served(&h, turn(&fresh_session(), Some(TOKEN))).await;
    assert_eq!(
        account, "b",
        "the store held the token, so the search covers a placement it made"
    );
    let bus_events = events_until_completions(&mut sub, 2).await;
    let mut seen = router_events_until(&mut router_events, |event| {
        matches!(event, RouterEvent::Decision { record, .. } if record.request.request_id == request_id)
    })
    .await;
    // A read queued behind every report the requests made, so the events they emitted are all in the channel.
    h.router.pins().await.unwrap();
    while let Ok(event) = router_events.try_recv() {
        seen.push(event);
    }
    let digest: String = Sha256::digest(TOKEN.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let issued = bus_events.iter().find_map(|event| match event {
        Event::RequestComplete(complete) if complete.request_id == refused_id => {
            Some(complete.response.issued_digest.clone())
        }
        _ => None,
    });
    let presented = bus_events.iter().find_map(|event| match event {
        Event::RequestObserved(observed) if observed.request_id == request_id => {
            Some(observed.fallback_digest.clone())
        }
        _ => None,
    });
    assert_eq!(
        (issued, presented),
        (Some(Some(digest.clone())), Some(Some(digest.clone()))),
        "the refusal's completion and the next request's observation each carry the digest"
    );
    let mut router_side: Vec<(String, String)> = Vec::new();
    for event in &seen {
        if let RouterEvent::Decision { record, .. } = event {
            router_side.push((
                "decision record".into(),
                serde_json::to_string(&**record).unwrap(),
            ));
        }
        router_side.push(("router event".into(), format!("{event:?}")));
    }
    let mut ledger_side: Vec<(String, String)> = Vec::new();
    for event in &bus_events {
        ledger_side.push(("bus event".into(), without_bodies(event)));
    }
    let mut assembler = phoebis_ledger::Assembler::new(std::sync::Arc::new(|| 0));
    let mut requests = 0;
    for record in bus_events
        .iter()
        .cloned()
        .flat_map(|event| assembler.observe(event))
    {
        if let phoebis_ledger::Record::Request {
            request, attempts, ..
        } = record
        {
            requests += 1;
            ledger_side.push(("request record".into(), format!("{request:?}")));
            for attempt in attempts {
                ledger_side.push(("attempt record".into(), format!("{attempt:?}")));
            }
        }
    }
    assert_eq!(requests, 2, "both requests assembled their rows");
    for (what, text) in &router_side {
        for needle in [TOKEN, digest.as_str()] {
            assert!(!text.contains(needle), "a {what} carries {needle}: {text}");
        }
    }
    for (what, text) in &ledger_side {
        assert!(!text.contains(TOKEN), "a {what} carries the token: {text}");
    }
    up.shutdown().await;
}

/// The token as a top-level member with the comma behind it, as a body that carries it ahead of `model` spells it.
fn credit_member() -> String {
    format!(r#""fallback_credit_token":"{TOKEN}","#)
}

/// The OAuth fixture's body as raw text: a top-level `container`, which binds the request to its account, with
/// `members` behind it, and the JSON escape of an e with an acute accent at the start of the first user message's
/// text, which a parse and a write would spell as the letter itself.
fn bound_body(members: &str) -> String {
    let escaped_e = format!("{}u00e9", '\\');
    String::from_utf8(body(BodyFixture::Oauth).to_vec())
        .expect("the fixture body is UTF-8")
        .replacen(
            r#"{"model""#,
            &format!(r#"{{"container":"cont_1",{members}"model""#),
            1,
        )
        .replacen(r#""text":""#, &format!(r#""text":"{escaped_e}"#), 1)
}

/// A request under a fresh session carrying `text` as its body.
fn bound_turn(text: &str) -> Request<Body> {
    let mut req = request_from_fixture(
        inference_head(FixtureKind::OauthNonFirstParty),
        text.as_bytes(),
        KEY,
    );
    set_header(&mut req, "x-claude-code-session-id", &fresh_session());
    req
}

/// Whether the body `sent` carried holds `text` anywhere in its bytes.
fn holds(sent: &RecordedRequest, text: &str) -> bool {
    sent.body.windows(text.len()).any(|w| w == text.as_bytes())
}

/// How many message requests reached the upstream.
fn messages_sent(up: &FakeUpstream) -> usize {
    up.requests()
        .iter()
        .filter(|r| r.line.starts_with("POST /v1/messages"))
        .count()
}

/// The status and the error code the relay answers `req` with, its body read to the end.
async fn answer_of(h: &Harness, req: Request<Body>) -> (u16, String) {
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let code = resp
        .headers()
        .get("x-phoebis-error-code")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("the body ends")
        .unwrap();
    (status, code)
}

/// The first turn, which `a`'s rate limit fails over to `b`, whose refusal issues the token, and a step past `a`'s
/// cooldown, so the strategy places the next request on `a` again.
async fn b_issues_the_token(h: &Harness) {
    assert_eq!(
        served(h, turn(&fresh_session(), None)).await.0,
        "b",
        "the rate limit failed the turn over to b"
    );
    step_past_the_cooldown(h);
}

/// Names `organization` in the stored identity of `account`, which keeps its uuid and its email, and reloads the
/// router.
async fn set_organization(h: &Harness, account: &str, organization: &str) {
    let mut identity = h
        .store
        .account(account)
        .unwrap()
        .expect("the account is paired")
        .identity
        .expect("an OAuth account holds an identity");
    identity.organization_uuid = Some(organization.into());
    h.store.set_identity(account, &identity).unwrap();
    h.router.reload().await.unwrap();
}

/// Removes `b` and pairs it again under its id, so the id names another account than the one that issued the token.
async fn pair_b_again(h: &Harness) {
    h.store.delete_account("b", "test").unwrap();
    h.store
        .create_account(&test_account_row(&oauth("b", B, 1)), None, NOW, "test")
        .unwrap();
    let row = h.store.account("b").unwrap().expect("b is there again");
    h.store
        .commit_credentials(
            "b",
            row.incarnation,
            row.lifecycle_generation,
            None,
            None,
            &NewBundle {
                access_token: Secret::new(B),
                refresh_token: Some(Secret::new(&format!("{B}-refresh"))),
                issued_at: NOW,
                expires_at: i64::MAX / 2,
                refresh_expires_at: None,
                scopes: "user:inference".into(),
            },
        )
        .unwrap();
    // The delete took the membership with it.
    h.store
        .set_pool_members("main", &[member("a", 0), member("b", 1)], "test")
        .unwrap();
    h.router.reload().await.unwrap();
}

#[tokio::test]
async fn a_non_portable_request_reaches_a_foreign_organizations_account_without_the_credit_token() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    set_organization(&h, "a", "org-one").await;
    set_organization(&h, "b", "org-two").await;

    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    let cut = last_message(&up);
    assert!(
        !holds(&cut, TOKEN),
        "the token stays off an account of another organization"
    );
    assert_eq!(served(&h, bound_turn(&bound_body(""))).await.0, "a");
    assert!(
        cut.body == last_message(&up).body,
        "the cut took the member and its comma, and each other byte is the one the body without a token carries"
    );

    set_organization(&h, "a", "org-two").await;
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        holds(&last_message(&up), TOKEN),
        "the token goes on to an account of the organization that issued it"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_request_toward_an_account_with_no_stored_organization_loses_the_credit_token() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    let snapshot = h.router.snapshot();
    assert_eq!(
        (snapshot.organization("a"), snapshot.organization("b")),
        (None, None),
        "the harness pairs both accounts with no organization"
    );
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        !holds(&last_message(&up), TOKEN),
        "two accounts of no known organization are not one organization"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_token_that_no_refusal_issued_is_cut_toward_an_account_of_a_known_organization() {
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, json_200());
    let h = harness(&up, &accounts(), pool()).await;
    set_organization(&h, "a", "org-one").await;
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        !holds(&last_message(&up), TOKEN),
        "a token the relay holds no issuer for names no organization"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_credit_member_with_a_number_value_is_cut_toward_an_account_of_a_known_organization() {
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, json_200());
    let h = harness(&up, &accounts(), pool()).await;
    set_organization(&h, "a", "org-one").await;
    assert_eq!(
        served(
            &h,
            bound_turn(&bound_body(r#""fallback_credit_token":42,"#))
        )
        .await
        .0,
        "a"
    );
    assert!(
        !holds(&last_message(&up), "fallback_credit_token"),
        "a member whose value is no string leaves the body as a string token does"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_credit_member_that_the_cut_cannot_take_out_refuses_the_request() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    set_organization(&h, "a", "org-one").await;
    set_organization(&h, "b", "org-two").await;
    let twice = credit_member().repeat(2);
    let escaped_key = format!(r#""fallback_credit_t{}u006fken":"{TOKEN}","#, '\\');

    let sent = messages_sent(&up);
    assert_eq!(
        answer_of(&h, bound_turn(&bound_body(&twice))).await,
        (400, "body_shape".to_string()),
        "a member spelled twice"
    );
    assert_eq!(
        answer_of(&h, bound_turn(&bound_body(&escaped_key))).await,
        (400, "body_shape".to_string()),
        "a member under an escaped key"
    );
    assert_eq!(
        messages_sent(&up),
        sent,
        "neither body reached the upstream"
    );

    // Inside the issuer's organization the cut does not run, and the admission refuses the member carried twice.
    set_organization(&h, "a", "org-two").await;
    assert_eq!(
        answer_of(&h, bound_turn(&bound_body(&twice))).await,
        (400, "body_shape".to_string()),
        "a member spelled twice inside the issuer's organization"
    );
    assert_eq!(
        messages_sent(&up),
        sent,
        "the body did not reach the upstream"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_token_whose_issuer_was_replaced_under_its_id_is_cut() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    pair_b_again(&h).await;
    set_organization(&h, "a", "org-one").await;
    set_organization(&h, "b", "org-one").await;
    assert_eq!(
        h.router.snapshot().account("b").map(|b| b.incarnation),
        Some(2),
        "the id names another account than the issuer"
    );
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        !holds(&last_message(&up), TOKEN),
        "the account now under the issuer's id names nothing of the issuer's organization"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_request_back_to_an_api_key_issuer_keeps_the_credit_token() {
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, json_200());
    up.push_credential_rule(A, MESSAGES, rate_limited());
    up.add_credential_rule(API_KEY, MESSAGES, json_200());
    up.push_credential_rule(API_KEY, MESSAGES, refusal_stream(TOKEN));
    let h = harness(&up, &[oauth("a", A, 0), api_key("k", API_KEY, 1)], pool()).await;
    let session = fresh_session();
    assert_eq!(
        served(&h, turn(&session, None)).await.0,
        "k",
        "a's rate limit failed the turn over to k, whose refusal issues the token"
    );
    step_past_the_cooldown(&h);
    assert_eq!(
        h.router.snapshot().organization("k"),
        None,
        "no answer of k named an organization"
    );

    let mut bound = bound_turn(&bound_body(&credit_member()));
    set_header(&mut bound, "x-claude-code-session-id", &session);
    assert_eq!(
        served(&h, bound).await.0,
        "k",
        "the session's pin binds the request to k, though a comes first"
    );
    assert!(
        holds(&last_message(&up), TOKEN),
        "the token stays on a request to the account that issued it"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_portable_request_that_lands_off_its_issuer_on_an_account_of_an_unknown_organization_goes_upstream_without_the_credit_token(
) {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    up.push_credential_rule(B, MESSAGES, rate_limited());
    assert_eq!(
        served(&h, turn(&fresh_session(), Some(TOKEN))).await.0,
        "a",
        "b's rate limit failed the request that the token placed on b over to a"
    );
    assert!(
        !holds(&last_message(&up), TOKEN),
        "the token stays off an account that the router knows no organization for"
    );
    up.shutdown().await;
}

/// Two organization ids in the form the upstream's header gives them.
const FIRST_ORGANIZATION: &str = "0a1b2c3d-4e5f-4a6b-8c7d-00000000000a";
const SECOND_ORGANIZATION: &str = "0a1b2c3d-4e5f-4a6b-8c7d-00000000000b";

/// The secret of the case's API-key account.
const API_KEY: &str = "sk-ant-api03-CREDITKK";

/// A plain answer whose head names `organization` as the one that served the request.
fn answered_under(organization: &str) -> Respond {
    json_200_with_headers(&[("anthropic-organization-id", organization)])
}

#[tokio::test]
async fn an_answer_that_names_another_organization_than_the_stored_one_cuts_the_token_that_was_kept(
) {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    set_organization(&h, "a", FIRST_ORGANIZATION).await;
    set_organization(&h, "b", FIRST_ORGANIZATION).await;
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        holds(&last_message(&up), TOKEN),
        "both stored identities name the issuer's organization"
    );

    up.push_credential_rule(A, MESSAGES, answered_under(SECOND_ORGANIZATION));
    assert_eq!(served(&h, bound_turn(&bound_body(""))).await.0, "a");
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        !holds(&last_message(&up), TOKEN),
        "a's answer named another organization than the issuer's"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_api_key_account_that_answered_once_under_the_issuers_organization_keeps_a_token_from_that_issuer(
) {
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(API_KEY, MESSAGES, json_200());
    up.push_credential_rule(API_KEY, MESSAGES, rate_limited());
    up.add_credential_rule(B, MESSAGES, json_200());
    up.push_credential_rule(B, MESSAGES, refusal_stream(TOKEN));
    let h = harness(&up, &[api_key("a", API_KEY, 0), oauth("b", B, 1)], pool()).await;
    b_issues_the_token(&h).await;
    set_organization(&h, "b", FIRST_ORGANIZATION).await;

    up.push_credential_rule(API_KEY, MESSAGES, answered_under(FIRST_ORGANIZATION));
    assert_eq!(served(&h, bound_turn(&bound_body(""))).await.0, "a");
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        holds(&last_message(&up), TOKEN),
        "the API-key account's answer named the issuer's organization"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_header_value_that_is_no_uuid_leaves_the_stored_organization() {
    let up = upstream(refusal_stream(TOKEN)).await;
    let h = harness(&up, &accounts(), pool()).await;
    b_issues_the_token(&h).await;
    set_organization(&h, "a", FIRST_ORGANIZATION).await;
    set_organization(&h, "b", FIRST_ORGANIZATION).await;

    // 36 letters and no hyphen, so a check of the length alone would take the value for a UUID.
    up.push_credential_rule(
        A,
        MESSAGES,
        answered_under("abcdefghijklmnopqrstuvwxyzabcdefghij"),
    );
    assert_eq!(served(&h, bound_turn(&bound_body(""))).await.0, "a");
    assert_eq!(
        served(&h, bound_turn(&bound_body(&credit_member())))
            .await
            .0,
        "a"
    );
    assert!(
        holds(&last_message(&up), TOKEN),
        "a's stored identity still names the issuer's organization"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_answer_that_teaches_an_organization_writes_it_to_the_stored_identity_and_none_for_an_account_with_no_identity(
) {
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, answered_under(SECOND_ORGANIZATION));
    up.push_credential_rule(A, MESSAGES, rate_limited());
    up.add_credential_rule(API_KEY, MESSAGES, answered_under(SECOND_ORGANIZATION));
    let h = harness(&up, &[oauth("a", A, 0), api_key("k", API_KEY, 1)], pool()).await;
    set_organization(&h, "a", FIRST_ORGANIZATION).await;
    let stored = h
        .store
        .account("a")
        .unwrap()
        .expect("a is paired")
        .identity
        .expect("an OAuth account holds an identity");

    assert_eq!(
        served(&h, turn(&fresh_session(), None)).await.0,
        "k",
        "a's rate limit failed the turn over to k"
    );
    step_past_the_cooldown(&h);
    assert_eq!(served(&h, turn(&fresh_session(), None)).await.0, "a");
    // The shutdown serves the reports queued ahead of it and lands each write that the routing writer holds.
    h.router.shutdown().await.unwrap();
    assert_eq!(
        h.store.account("a").unwrap().expect("a stands").identity,
        Some(Identity {
            organization_uuid: Some(SECOND_ORGANIZATION.into()),
            ..stored
        }),
        "a's identity names the organization of its answer and keeps its account and its email"
    );
    assert_eq!(
        h.store.account("k").unwrap().expect("k stands").identity,
        None,
        "an API-key account holds no identity to write"
    );
    up.shutdown().await;
}

/// The rate-limit tier the round case puts its account on, which its pricer keys on.
const ROUND_TIER: &str = "default_claude_max_20x";

/// An answer whose stop reason ends the turn.
fn end_turn_answer() -> Respond {
    Respond::Json {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: br#"{"id":"msg_turn","type":"message","role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn","usage":{"input_tokens":10,"output_tokens":1}}"#.to_vec(),
    }
}

/// The OAuth fixture's body under `session` and the turn class `class`, for the agent `agent` where one is named.
fn classed_turn(session: &str, class: &str, agent: Option<&str>) -> Request<Body> {
    let mut req = turn(session, None);
    set_header(&mut req, "x-claude-code-request-class", class);
    if let Some(agent) = agent {
        set_header(&mut req, "x-claude-code-agent-id", agent);
    }
    req
}

#[tokio::test]
async fn a_subagents_answer_that_ends_its_turn_leaves_its_pin_out_of_a_round_and_a_mains_does_not()
{
    use phoebis_routing::{
        burn_average_ms, Report, RouterConfig, SharePricer, UtilizationSample, WindowReading,
        WindowSource, FIVE_HOUR,
    };
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, end_turn_answer());
    // Every pin on the tier burns a tenth of the 5-hour window an hour, so each one the round walks is priced.
    let h = harness_with_router_config(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec::default(),
        RouterConfig {
            share: SharePricer::new(|_, _, _, _, _, _| None).with_rate(
                |window, _, tier, _, _, _| {
                    (window == FIVE_HOUR && tier == ROUND_TIER).then_some(0.1 / 3_600.0)
                },
            ),
            ..RouterConfig::default()
        },
    )
    .await;
    h.store
        .set_profile(
            "a",
            "{}",
            &phoebis_store::SubscriptionRow {
                tier: Some(ROUND_TIER.into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    h.router.reload().await.unwrap();
    let pool = h.store.pool("main").unwrap().expect("the harness pool");
    // Two burn averages on, so the window's stamp below stands past the trigger's wait at the round.
    let at = NOW + 2 * burn_average_ms(&pool);
    h.clock.store(at, Ordering::SeqCst);
    // s2's main places the pin whose next request runs the round. In s1 the main turn and a subagent's each end
    // with `end_turn`.
    let s1 = fresh_session();
    let s2 = fresh_session();
    served(&h, classed_turn(&s2, "main", None)).await;
    served(&h, classed_turn(&s1, "main", None)).await;
    served(&h, classed_turn(&s1, "subagent", Some("sub"))).await;
    h.router
        .report(Report::Sample {
            account_id: "a".into(),
            sample: UtilizationSample::default().with(
                FIVE_HOUR,
                WindowReading {
                    utilization: 0.9,
                    reset: None,
                    observed_at: at,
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
    h.router
        .stamp_projection_over("main", "a", FIVE_HOUR, NOW, None)
        .await;
    let mut events = h.router.subscribe_events();
    served(&h, classed_turn(&s2, "main", None)).await;
    let seen = router_events_until(&mut events, |event| {
        matches!(event, RouterEvent::SheddingRound { .. })
    })
    .await;
    let Some(RouterEvent::SheddingRound { round, .. }) = seen.last() else {
        unreachable!("the wait ends on the round");
    };
    let skip_of = |agent: &str| {
        round
            .pins
            .iter()
            .find(|p| p.session_id == s1 && p.agent_id == agent)
            .unwrap_or_else(|| panic!("s1's {agent} pin is on the account: {round:?}"))
            .skip
    };
    assert_eq!(
        skip_of("sub"),
        Some("ended"),
        "the subagent's end_turn ended its agent"
    );
    assert_ne!(
        skip_of("main"),
        Some("ended"),
        "a main turn's end_turn ends no agent"
    );
    up.shutdown().await;
}

/// An answer whose stop reason asks for a tool, which ends no turn's agent.
fn tool_use_answer() -> Respond {
    Respond::Json {
        status: 200,
        headers: vec![("content-type".into(), "application/json".into())],
        body: br#"{"id":"msg_tool","type":"message","role":"assistant","content":[{"type":"tool_use","id":"toolu_1","name":"read","input":{}}],"stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":1}}"#.to_vec(),
    }
}

#[tokio::test]
async fn a_probe_that_replays_a_subagents_turn_ends_no_agent_though_its_answer_ends_the_turn() {
    use phoebis_routing::{
        burn_average_ms, Report, RouterConfig, SharePricer, UtilizationSample, WindowReading,
        WindowSource, FIVE_HOUR,
    };
    let up = FakeUpstream::start(Vec::new()).await;
    up.add_credential_rule(A, MESSAGES, end_turn_answer());
    // Every pin on the tier burns a tenth of the 5-hour window an hour, so each one the round walks is priced.
    let h = harness_with_router_config(
        &up,
        &[oauth("a", A, 0)],
        PoolSpec::default(),
        RouterConfig {
            share: SharePricer::new(|_, _, _, _, _, _| None).with_rate(
                |window, _, tier, _, _, _| {
                    (window == FIVE_HOUR && tier == ROUND_TIER).then_some(0.1 / 3_600.0)
                },
            ),
            ..RouterConfig::default()
        },
    )
    .await;
    h.store
        .set_profile(
            "a",
            "{}",
            &phoebis_store::SubscriptionRow {
                tier: Some(ROUND_TIER.into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    h.router.reload().await.unwrap();
    let pool = h.store.pool("main").unwrap().expect("the harness pool");
    // Two burn averages on, so the window's stamp below stands past the trigger's wait at the round.
    let at = NOW + 2 * burn_average_ms(&pool);
    h.clock.store(at, Ordering::SeqCst);
    // s2's main places the pin whose next request runs the round. s1's subagent turn stops for a tool, so its agent
    // stands, and a keepalive probe then replays that turn and is answered with `end_turn`.
    let s1 = fresh_session();
    let s2 = fresh_session();
    served(&h, classed_turn(&s2, "main", None)).await;
    served(&h, classed_turn(&s1, "main", None)).await;
    up.push_credential_rule(A, MESSAGES, tool_use_answer());
    served(&h, classed_turn(&s1, "subagent", Some("sub"))).await;
    let mut probe = classed_turn(&s1, "subagent", Some("sub"));
    probe.headers_mut().remove("authorization");
    probe
        .extensions_mut()
        .remove::<phoebis_relay::OriginalHead>();
    let resp = h
        .relay
        .probe(
            phoebis_relay::Probe {
                key_id: "desktop".into(),
                key_generation: h.store.api_key("desktop").unwrap().unwrap().created_at,
                holder: phoebis_routing::Holder {
                    account_id: "a".into(),
                    incarnation: h.store.account("a").unwrap().unwrap().incarnation,
                },
            },
            probe,
        )
        .await;
    assert_eq!(resp.status(), 200);
    tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("the probe's body ends")
        .unwrap();
    h.router
        .report(Report::Sample {
            account_id: "a".into(),
            sample: UtilizationSample::default().with(
                FIVE_HOUR,
                WindowReading {
                    utilization: 0.9,
                    reset: None,
                    observed_at: at,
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
    h.router
        .stamp_projection_over("main", "a", FIVE_HOUR, NOW, None)
        .await;
    let mut events = h.router.subscribe_events();
    served(&h, classed_turn(&s2, "main", None)).await;
    let seen = router_events_until(&mut events, |event| {
        matches!(event, RouterEvent::SheddingRound { .. })
    })
    .await;
    let Some(RouterEvent::SheddingRound { round, .. }) = seen.last() else {
        unreachable!("the wait ends on the round");
    };
    let sub = round
        .pins
        .iter()
        .find(|p| p.session_id == s1 && p.agent_id == "sub")
        .unwrap_or_else(|| panic!("s1's subagent pin is on the account: {round:?}"));
    assert_ne!(
        sub.skip,
        Some("ended"),
        "a probe replays the turn's class and stop reason, so it ends no agent: {round:?}"
    );
    up.shutdown().await;
}
