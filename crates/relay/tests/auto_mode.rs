//! The client's request for a server-side auto mode check: its `safeguards` member and the
//! `dangerous-tool-use-2026-09-03` beta travel as sent for each key, and a body whose billing stamp the restamp cannot
//! reach is refused before anything reaches the upstream.
mod common;
use common::*;

use fake_upstream::{FakeUpstream, RecordedRequest, Respond, Rule};
use http_body_util::BodyExt;
use phoebis_profile::fixtures::{
    body, inference_head, with_dangerous_tool_use_beta, with_safeguards, BodyFixture, FixtureKind,
    DANGEROUS_TOOL_USE_BETA, SAFEGUARDS_MEMBER,
};
use tower::ServiceExt;

const OA: &str = "sk-ant-oat01-AAAA0001";

fn messages_rule(respond: Respond) -> Rule {
    Rule {
        path_prefix: "/v1/messages".into(),
        respond,
    }
}

/// The one OAuth account every inference test runs on, with the uuid the recorded bodies are compared under.
fn account() -> TestAccount {
    TestAccount {
        uuid: Some(ACCOUNT_UUID),
        ..oauth("acct", OA, 0)
    }
}

/// The recorded first-party body with the member spliced in and re-signed, as the client in auto mode stamps it.
fn first_party_with_safeguards() -> Vec<u8> {
    phoebis_cch::sign(&with_safeguards(body(BodyFixture::FirstParty))).unwrap()
}

/// The fixture head of `kind` with the beta the client sends beside the member.
fn head_with_beta(kind: FixtureKind) -> Vec<u8> {
    with_dangerous_tool_use_beta(inference_head(kind))
}

/// The `anthropic-beta` list a raw head carries, in its order.
fn caller_betas(head: &[u8]) -> Vec<String> {
    String::from_utf8(head.to_vec())
        .unwrap()
        .split("\r\n")
        .find_map(|line| {
            line.split_once(':')
                .filter(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
                .map(|(_, value)| value.split(',').map(|b| b.trim().to_string()).collect())
        })
        .unwrap_or_default()
}

/// The account's uuid spliced into the recorded identity slot, as the relay does before it signs.
fn with_uuid(native: &[u8]) -> Vec<u8> {
    String::from_utf8(native.to_vec())
        .unwrap()
        .replacen(
            r#"\"account_uuid\":\"\""#,
            &format!(r#"\"account_uuid\":\"{ACCOUNT_UUID}\""#),
            1,
        )
        .into_bytes()
}

fn stamp(body: &[u8]) -> Vec<u8> {
    let at = body
        .windows(4)
        .position(|w| w == b"cch=")
        .expect("a stamped body")
        + 4;
    body[at..at + 5].to_vec()
}

struct Relayed {
    status: u16,
    code: String,
    answer: Vec<u8>,
    sent: Vec<RecordedRequest>,
}

/// One request through a fresh harness on `accounts` under `pool`, answered by `respond`.
async fn relay(
    accounts: &[TestAccount],
    pool: PoolSpec,
    respond: Respond,
    head: &[u8],
    sent_body: &[u8],
) -> Relayed {
    let up = FakeUpstream::start(vec![messages_rule(respond)]).await;
    let h = harness(&up, accounts, pool).await;
    let resp = h
        .app
        .clone()
        .oneshot(request_from_fixture(head, sent_body, KEY))
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let code = resp
        .headers()
        .get("x-phoebis-error-code")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();
    let answer = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let sent = up.requests();
    up.shutdown().await;
    Relayed {
        status,
        code,
        answer,
        sent,
    }
}

fn ok_answer() -> Vec<u8> {
    match json_200() {
        Respond::Json { body, .. } => body,
        _ => unreachable!("json_200 is a JSON answer"),
    }
}

/// One request of `kind` carrying the member and the beta, through the checks both fixtures share. Answers the body
/// the upstream received.
async fn passed_through_unchanged(kind: FixtureKind, sent_body: &[u8]) -> Vec<u8> {
    let head = head_with_beta(kind);
    let r = relay(
        &[account()],
        PoolSpec::default(),
        json_200(),
        &head,
        sent_body,
    )
    .await;
    assert_eq!(r.status, 200);
    assert_eq!(
        r.answer,
        ok_answer(),
        "the answer reaches the caller as sent"
    );
    let received = &r.sent[0].body;
    assert!(
        received.ends_with(&[b",", SAFEGUARDS_MEMBER.as_bytes(), br#","stream":true}"#].concat()),
        "the member travels verbatim where the client put it"
    );
    // The restoration adds `tool-provenance-2026-10-26` to the reduced list at its first-party place, which the
    // restoration suite grades, so each other token is compared here. The cut also leaves the first-party client's
    // own token uncompared, and `the_first_party_body_relays_as_the_base_commit_relayed_it` in `regression_guard.rs`
    // reads that head byte for byte.
    let without_restored = |list: Vec<String>| -> Vec<String> {
        list.into_iter()
            .filter(|token| token != "tool-provenance-2026-10-26")
            .collect()
    };
    assert_eq!(
        without_restored(beta_list(&r.sent[0])),
        without_restored(caller_betas(&head))
    );
    assert_eq!(
        beta_list(&r.sent[0]).last().map(String::as_str),
        Some(DANGEROUS_TOOL_USE_BETA),
        "the beta stays where the caller put it"
    );
    received.clone()
}

#[tokio::test]
async fn the_default_passes_the_member_and_the_beta_through_unchanged() {
    // The first-party hash is re-signed over the edited bytes.
    let received =
        passed_through_unchanged(FixtureKind::OauthFirstParty, &first_party_with_safeguards())
            .await;
    assert_eq!(phoebis_cch::sign(&received).unwrap(), received);
    // The reduced line's restored `cch` is the client's placeholder, unsigned.
    let received = passed_through_unchanged(
        FixtureKind::OauthNonFirstParty,
        &with_safeguards(body(BodyFixture::Oauth)),
    )
    .await;
    assert_eq!(stamp(&received), b"00000");
}

/// The recorded first-party body with the member and the account's uuid, its billing line under a `text` key
/// spelled with an escape and stamped as a client serializing that spelling stamps it: the relay's restamp
/// cannot reach it.
fn first_party_with_an_escaped_stamp() -> Vec<u8> {
    let mut sent = String::from_utf8(with_uuid(&with_safeguards(body(BodyFixture::FirstParty))))
        .unwrap()
        .replacen(
            r#""text":"x-anthropic-billing-header"#,
            r#""te\u0078t":"x-anthropic-billing-header"#,
            1,
        )
        .into_bytes();
    let at = sent
        .windows(4)
        .position(|w| w == b"cch=")
        .expect("a stamped body")
        + 4;
    // The hash reads where the digits start and nothing of the line.
    let location = phoebis_cch::CchLocation {
        digits_start: at,
        line: (at, at),
    };
    let digits = phoebis_cch::expected_digits(&sent, &location).unwrap();
    sent[at..at + 5].copy_from_slice(&digits);
    sent
}

#[tokio::test]
async fn a_stamp_the_restamp_cannot_reach_is_refused_before_any_edit() {
    let head = head_with_beta(FixtureKind::OauthFirstParty);
    let sent_body = first_party_with_an_escaped_stamp();
    assert!(
        phoebis_cch::find_cch(&sent_body).is_none(),
        "the raw walk misses the stamp"
    );

    // Admission refuses the body whether or not an edit would move the bytes under the stamp, since a stamp the raw
    // walk cannot read is one the drift check never verified.
    let r = relay(
        &[account()],
        PoolSpec::default(),
        json_200(),
        &head,
        &sent_body,
    )
    .await;
    assert_eq!(r.status, 400);
    assert_eq!(r.code, "body_shape");
    assert!(
        String::from_utf8_lossy(&r.answer).contains("billing stamp"),
        "the message names the stamp: {}",
        String::from_utf8_lossy(&r.answer)
    );
    assert!(r.sent.is_empty(), "nothing reached the upstream");
}
