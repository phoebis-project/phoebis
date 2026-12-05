//! A body whose top-level object repeats a member, whose billing line's path repeats a member or spells one with an
//! escape, or that the relay's parser cannot read, is refused before anything reaches the upstream.

mod common;

use common::*;
use fake_upstream::{FakeUpstream, Respond, Rule};

fn ok_rule() -> Rule {
    Rule {
        path_prefix: "/v1/messages".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"id":"msg_1","type":"message","content":[],"usage":{"input_tokens":1,"output_tokens":1}}"#
                .to_vec(),
        },
    }
}

#[tokio::test]
async fn a_second_top_level_model_is_refused_before_admission() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    for body in [
        concat!(
            r#"{"model":"claude-sonnet-4-5","model":"claude-opus-5","#,
            r#""messages":[],"max_tokens":8}"#
        ),
        concat!(
            r#"{"model":"claude-sonnet-4-5","messages":[],"max_tokens":8,"#,
            r#""model":"claude-opus-5"}"#
        ),
    ] {
        let (status, code, text) = send(&h, "/v1/messages", body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(code, "body_shape", "{text}");
        assert!(
            // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
            text.contains(r#"top-level member \"model\" more than once"#),
            "{text}"
        );
    }
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_repeated_metadata_or_stream_member_is_refused_and_a_nested_repeat_is_not() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    let twice = concat!(
        r#"{"model":"claude-sonnet-4-5","metadata":{"user_id":"a"},"#,
        r#""metadata":{"user_id":"b"},"messages":[],"max_tokens":8}"#
    );
    let (status, code, text) = send(&h, "/v1/messages", twice).await;
    assert_eq!(status, 400);
    assert_eq!(code, "body_shape");
    assert!(
        // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
        text.contains(r#"top-level member \"metadata\" more than once"#),
        "{text}"
    );
    let streams = r#"{"model":"claude-sonnet-4-5","stream":false,"stream":true,"messages":[],"max_tokens":8}"#;
    let (status, code, text) = send(&h, "/v1/messages", streams).await;
    assert_eq!(status, 400);
    assert_eq!(code, "body_shape");
    assert!(
        // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
        text.contains(r#"top-level member \"stream\" more than once"#),
        "{text}"
    );
    assert!(up.requests().is_empty());
    // A repeat of a `metadata` member the relay never reads is the upstream's to judge, and the wire is unchanged
    // for it.
    let nested = concat!(
        r#"{"model":"claude-sonnet-4-5","metadata":{"model":"x","model":"y","#,
        r#""user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"},"messages":[],"max_tokens":8}"#
    );
    let (status, _, _) = send(&h, "/v1/messages", nested).await;
    assert_eq!(status, 200);
    let received: serde_json::Value = serde_json::from_slice(&up.requests()[0].body).unwrap();
    assert_eq!(received["model"], "claude-sonnet-4-5");
    up.shutdown().await;
}

#[tokio::test]
async fn a_repeated_metadata_user_id_is_refused_raw_or_escaped_and_a_repeat_inside_a_tool_input_is_not(
) {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The account splice lands on one spelling and a last-wins parser upstream would read the other.
    for (first, second) in [
        ("user_id", "user_id"),
        ("user_id", "\\u0075ser_id"),
        ("\\u0075ser_id", "user_id"),
    ] {
        let body = format!(
            r#"{{"model":"claude-sonnet-4-5","metadata":{{"{first}":"a","{second}":"b"}},"messages":[],"max_tokens":8}}"#
        );
        let (status, code, text) = send(&h, "/v1/messages", &body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(code, "body_shape", "{text}");
        assert!(
            // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
            text.contains(r#"member \"metadata.user_id\" more than once"#),
            "{text}"
        );
        assert!(!text.contains("top-level"), "{text}");
    }
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    // The same object inside a tool call's input is the client's data, relayed as sent.
    let tool_input = concat!(
        r#"{"model":"claude-sonnet-4-5","messages":[{"role":"assistant","content":[{"type":"tool_use","#,
        r#""id":"t1","name":"x","input":{"metadata":{"user_id":"a","user_id":"b"}}}]}],"max_tokens":8,"#,
        r#""metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#
    );
    let (status, _, text) = send(&h, "/v1/messages", tool_input).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(
        up.requests()[0].body,
        tool_input.as_bytes(),
        "the wire body is the one sent"
    );
    up.shutdown().await;
}

/// A Claude Code inference body whose `metadata.user_id` string reads `user_id` between its quotes, escapes as given.
fn with_user_id(user_id: &str) -> String {
    format!(
        r#"{{"model":"claude-sonnet-4-5","messages":[],"max_tokens":8,"metadata":{{"user_id":"{user_id}"}}}}"#
    )
}

#[tokio::test]
async fn a_user_id_that_carries_account_uuid_twice_at_its_top_level_is_refused_for_its_shape() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The edit writes the first key, and a last-wins parser upstream reads the second.
    let user_id = r#"{\"account_uuid\":\"a\",\"account_uuid\":\"b\"}"#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(user_id)).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_user_id_whose_one_account_uuid_stands_inside_a_nested_value_is_refused_by_the_contract()
{
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The search behind the edit finds the nested key, which is not the account's.
    let user_id = r#"{\"a\":{\"account_uuid\":\"x\"}}"#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(user_id)).await;
    assert_eq!(status, 403, "{text}");
    assert_eq!(code, "client_contract", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_user_id_with_a_nested_account_uuid_ahead_of_its_top_level_key_is_refused_for_its_shape()
{
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // Each quote from the nested value's end to the top-level value's start is spelled `\u0022`, which the search
    // does not read as a quote, so its span runs from the nested value to the top-level value's end and only the
    // place of its match tells the nested key from the top-level one.
    let user_id = r#"{\"a\":{\"account_uuid\":\"x\u0022},\u0022account_uuid\u0022:\u0022y\"}"#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(user_id)).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_user_id_with_a_second_object_behind_its_first_is_refused_for_its_shape() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The walk that counts the key ends at the first object's closing brace, so the second object's value would
    // reach the upstream as the caller wrote it.
    let user_id = r#"{\"account_uuid\":\"a\"}{\"account_uuid\":\"b\"}"#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(user_id)).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn an_account_uuid_value_with_a_quote_is_refused_for_its_shape_and_one_with_a_backslash_takes_the_accounts_value(
) {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The search ends the value at its first escaped quote, so the edit would cut a value with a quote short.
    let quoted = r#"{\"account_uuid\":\"a\\\"b\"}"#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(quoted)).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    // The account is an API key, whose value is the empty string, written over the whole value.
    let backslashed = r#"{\"account_uuid\":\"a\\\\b\"}"#;
    let (status, _, text) = send(&h, "/v1/messages", &with_user_id(backslashed)).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(up.requests().len(), 1);
    let received: serde_json::Value = serde_json::from_slice(&up.requests()[0].body).unwrap();
    let user_id: serde_json::Value =
        serde_json::from_str(received["metadata"]["user_id"].as_str().unwrap()).unwrap();
    assert_eq!(user_id["account_uuid"], "");
    up.shutdown().await;
}

#[tokio::test]
async fn a_user_id_whose_one_account_uuid_has_a_space_ahead_of_its_colon_is_refused_for_its_shape()
{
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The search misses this spelling of the key, which the string holds at its top level.
    let user_id = r#"{\"account_uuid\" :\"a\"}"#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(user_id)).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_user_id_whose_object_breaks_off_is_refused_for_its_shape() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The walk stops ahead of the closing brace and counts no key, so the string answers for its shape whatever its
    // keys, where a count of none would hand it to the contract.
    let user_id = r#"{\"session_id\":\"s\""#;
    let (status, code, text) = send(&h, "/v1/messages", &with_user_id(user_id)).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_scan_that_cannot_finish_refuses_the_body_and_a_deep_single_member_is_admitted() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    let deep = |levels: usize| format!("{}1{}", "[".repeat(levels), "]".repeat(levels));
    // An allowed first spelling, a value the scanner will not enter, and a restricted second spelling behind
    // it: the scan stops before the repeat, and an unfinished scan proves nothing.
    let past_the_scan = format!(
        r#"{{"model":"claude-sonnet-4-5","padding":{},"model":"claude-opus-5","messages":[],"max_tokens":8}}"#,
        deep(130)
    );
    let (status, code, text) = send(&h, "/v1/messages", &past_the_scan).await;
    assert_eq!(status, 400);
    assert_eq!(code, "invalid_body");
    assert!(text.contains("nests deeper than the relay reads"), "{text}");
    // The second spelling escaped: the keys are compared decoded.
    let escaped_key = "\\u006dodel";
    let escaped = format!(
        r#"{{"model":"claude-sonnet-4-5","messages":[],"max_tokens":8,"{escaped_key}":"claude-opus-5"}}"#
    );
    let (status, code, text) = send(&h, "/v1/messages", &escaped).await;
    assert_eq!(status, 400);
    assert_eq!(code, "body_shape");
    assert!(
        // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
        text.contains(r#"top-level member \"model\" more than once"#),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    // One spelling and a value nested past anything a client sends, inside the scanner's depth: admitted, and
    // the guard bodies nest under ten levels, so the regression guard is untouched.
    let within = format!(
        r#"{{"model":"claude-sonnet-4-5","padding":{},"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}}"}}}}"#,
        deep(100)
    );
    let (status, _, _) = send(&h, "/v1/messages", &within).await;
    assert_eq!(status, 200);
    up.shutdown().await;
}

#[tokio::test]
async fn a_model_spelled_only_with_an_escape_is_refused_as_missing() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The repeat check reads the decoded key as one `model`, and the model lookup reads a key by its own bytes, as
    // the splice that rewrites the model does, so the escaped spelling names no model the relay could route on.
    let body = r#"{"\u006dodel":"claude-sonnet-4-5","messages":[],"max_tokens":8,"metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#;
    let (status, code, text) = send(&h, "/v1/messages", body).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "missing_model", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_top_level_key_that_does_not_decode_refuses_the_body() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // A lone surrogate escape: the scanner walks the key and a decoder refuses it, so the repeat check cannot say
    // which member it names.
    let body = r#"{"model":"claude-sonnet-4-5","messages":[],"max_tokens":8,"\udc00":1,"metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}"#;
    let (status, code, text) = send(&h, "/v1/messages", body).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "invalid_body", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_repeat_ahead_of_a_syntax_error_is_refused_as_the_repeat() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The comma missing after `messages` stops the walk past both spellings of `model`, and the repeat it already
    // read is the refusal, as a walk that stops on a repeat never reaches the error.
    let body =
        r#"{"model":"claude-sonnet-4-5","model":"claude-opus-5","messages":[] "max_tokens":8}"#;
    let (status, code, text) = send(&h, "/v1/messages", body).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(
        // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
        text.contains(r#"top-level member \"model\" more than once"#),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_second_top_level_model_is_refused_on_the_count_tokens_route_too() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    let body = concat!(
        r#"{"model":"claude-sonnet-4-5","model":"claude-opus-5","#,
        r#""messages":[]}"#
    );
    let (status, code, text) = send(&h, "/v1/messages/count_tokens", body).await;
    assert_eq!(status, 400);
    assert_eq!(code, "body_shape");
    assert!(
        // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
        text.contains(r#"top-level member \"model\" more than once"#),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_billing_block_repeating_its_text_is_refused_before_the_placeholder_exempts_it() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The drift check reads the first spelling and a last-wins parser upstream the second, raw or escaped.
    for second in ["text", "\\u0074ext"] {
        let body = format!(
            r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{PLACEHOLDER_LINE}","{second}":"{UNCHECKED_LINE}"}}],"messages":[],"max_tokens":8}}"#
        );
        let (status, code, text) = send(&h, "/v1/messages", &body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(code, "body_shape", "{text}");
        assert!(
            // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
            text.contains(r#"member \"system[0].text\" more than once"#),
            "{text}"
        );
    }
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    // A repeat in a later block is off the billing line's path and stays the upstream's to judge.
    let later = format!(
        r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{BARE_PLACEHOLDER_LINE}"}},{{"type":"text","text":"a","text":"b"}}],"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}}"}}}}"#
    );
    let (status, _, text) = send(&h, "/v1/messages", &later).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(up.requests().len(), 1);
    up.shutdown().await;
}

#[tokio::test]
async fn a_body_repeating_its_top_level_system_is_refused_before_the_placeholder_exempts_it() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    for second in ["system", "\\u0073ystem"] {
        let body = format!(
            r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{PLACEHOLDER_LINE}"}}],"messages":[],"max_tokens":8,"{second}":[{{"type":"text","text":"{UNCHECKED_LINE}"}}]}}"#
        );
        let (status, code, text) = send(&h, "/v1/messages", &body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(code, "body_shape", "{text}");
        assert!(
            // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
            text.contains(r#"top-level member \"system\" more than once"#),
            "{text}"
        );
    }
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_stamp_bearing_member_spelled_with_an_escape_is_refused_as_a_repeat_is() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // One spelling, escaped: the decoded walk reads the stamp, the raw walk the restamp edits through does not.
    // Refused whether or not an edit would touch the body, so the hash never travels unverified.
    for (system, text) in [("\\u0073ystem", "text"), ("system", "\\u0074ext")] {
        let body = format!(
            r#"{{"model":"claude-sonnet-4-5","{system}":[{{"type":"text","{text}":"{UNCHECKED_LINE}"}}],"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}}"}}}}"#
        );
        let (status, code, text) = send(&h, "/v1/messages", &body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(code, "body_shape", "{text}");
        assert!(
            text.contains("billing stamp the relay can neither check nor restamp"),
            "{text}"
        );
    }
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    // The raw spelling with the placeholder still travels: the placeholder claims no hash.
    let plain = format!(
        r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{BARE_PLACEHOLDER_LINE}"}}],"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}}"}}}}"#
    );
    let (status, _, text) = send(&h, "/v1/messages", &plain).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(up.requests().len(), 1);
    up.shutdown().await;
}

#[tokio::test]
async fn a_lone_surrogate_beside_an_escaped_stamp_token_is_refused_before_anything_is_sent() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // A strict decoder refuses each line for its lone surrogate, and the raw walk finds no stamp in it.
    for line in [
        r"x-anthropic-billing-header: v=1 \udc00 cch\u003d01234;",
        r"x-anthropic-billing-header\u003a v=1 \udc00 cch=01234;",
    ] {
        let body = format!(
            r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{line}"}}],"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}}"}}}}"#
        );
        let (status, code, text) = send(&h, "/v1/messages", &body).await;
        assert_eq!(status, 400, "{body}");
        assert_eq!(code, "body_shape", "{text}");
        assert!(
            text.contains("billing stamp the relay can neither check nor restamp"),
            "{text}"
        );
    }
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

/// A Claude Code inference body whose first `system` block carries `line`.
fn with_billing_line(line: &str) -> String {
    format!(
        r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{line}"}}],"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"session-a\"}}"}}}}"#
    )
}

#[tokio::test]
async fn a_field_that_begins_inside_an_escape_is_no_field_and_an_escape_ahead_of_the_field_is_stepped_over(
) {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // `\u00cc` decodes to one character, and its last two hex digits spell the `cc` of a placeholder ahead of the
    // field that a decoder reads, whose digits no signer wrote.
    let inside = with_billing_line(
        r"x-anthropic-billing-header: cc_version=2.1.269; cc_entrypoint=sdk-cli; \u00cch=00000; cch=abcde;",
    );
    let (status, code, text) = send(&h, "/v1/messages", &inside).await;
    assert_eq!(status, 403, "{text}");
    assert_eq!(code, "client_drift", "{text}");
    assert!(up.requests().is_empty(), "no account was chosen");
    // A two-byte escape right ahead of the field, which a step of six bytes would carry past the field's start.
    let ahead = phoebis_cch::sign(
        with_billing_line(
            r"x-anthropic-billing-header: cc_version=2.1.269; cc_entrypoint=sdk-cli; cc_workload=a\\; cch=00000;",
        )
        .as_bytes(),
    )
    .unwrap();
    let (status, _, text) = send(&h, "/v1/messages", std::str::from_utf8(&ahead).unwrap()).await;
    assert_eq!(status, 200, "{text}");
    assert_eq!(up.requests().len(), 1);
    up.shutdown().await;
}

#[tokio::test]
async fn a_run_that_reads_as_a_field_inside_an_escape_ahead_of_the_field_is_refused_as_drift() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The run inside `\u00cc` carries digits that are no placeholder and no hash computed over the body, and the
    // placeholder behind it is the one field a decoder reads.
    let ahead = with_billing_line(
        r"x-anthropic-billing-header: cc_version=2.1.269; cc_entrypoint=sdk-cli; \u00cch=12345; cch=00000;",
    );
    let (status, code, text) = send(&h, "/v1/messages", &ahead).await;
    assert_eq!(status, 403, "{text}");
    assert_eq!(code, "client_drift", "{text}");
    assert!(up.requests().is_empty(), "no account was chosen");
    up.shutdown().await;
}

#[tokio::test]
async fn a_name_with_no_readable_digits_ahead_of_the_field_is_refused_as_drift() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The field behind the name is signed, so a scan that passes over the name finds a hash that reproduces.
    let ahead = phoebis_cch::sign(
        with_billing_line(
            "x-anthropic-billing-header: cc_version=2.1.269; cc_entrypoint=sdk-cli; cch=9B244; cch=00000;",
        )
        .as_bytes(),
    )
    .unwrap();
    let (status, code, text) = send(&h, "/v1/messages", std::str::from_utf8(&ahead).unwrap()).await;
    assert_eq!(status, 403, "{text}");
    assert_eq!(code, "client_drift", "{text}");
    assert!(up.requests().is_empty(), "no account was chosen");
    up.shutdown().await;
}

#[tokio::test]
async fn a_first_field_spelled_with_an_escape_ahead_of_the_scanned_field_is_refused_for_its_shape()
{
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // `\u0063` spells the `c` of the field that a decoder reads first, and the raw bytes hold no `cch=` there, so the
    // scan reads the literal field behind it, whose hash the signer writes.
    let spelled = phoebis_cch::sign(
        with_billing_line(
            r"x-anthropic-billing-header: cc_version=2.1.269; cc_entrypoint=sdk-cli; \u0063ch=11111; cch=00000;",
        )
        .as_bytes(),
    )
    .unwrap();
    let (status, code, text) =
        send(&h, "/v1/messages", std::str::from_utf8(&spelled).unwrap()).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(
        text.contains("billing stamp the relay can neither check nor restamp"),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_line_whose_one_field_has_its_closing_mark_spelled_with_an_escape_is_refused_for_its_shape(
) {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // `\u003b` spells the field's closing mark, so the scan reads no field where a decoder reads one.
    let closing = with_billing_line(
        r"x-anthropic-billing-header: cc_version=2.1.269; cc_entrypoint=sdk-cli; cch=01234\u003b",
    );
    let (status, code, text) = send(&h, "/v1/messages", &closing).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(
        text.contains("billing stamp the relay can neither check nor restamp"),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_billing_line_the_strict_decoder_cannot_read_is_refused_for_its_shape() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The raw walk reads past a lone surrogate escape, and the restoration decodes the line to fill its absent
    // fields. The line names no version and claims no hash, so neither drift check reads it first.
    let line = r"x-anthropic-billing-header: cc_entrypoint=sdk-cli; cc_workload=\udc00;";
    let body = format!(
        r#"{{"model":"claude-sonnet-4-5","system":[{{"type":"text","text":"{line}"}}],"messages":[],"max_tokens":8,"metadata":{{"user_id":"{{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}}"}}}}"#
    );
    let (status, code, text) = send(&h, "/v1/messages", &body).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(
        text.contains("billing line the relay cannot decode"),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_byte_behind_the_bodys_object_refuses_it() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The walk that finds the members ends at the object's closing brace, so the parser alone reads the byte behind it.
    let body = concat!(
        r#"{"model":"claude-sonnet-4-5","messages":[],"max_tokens":8,"#,
        r#""metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"}}x"#
    );
    let (status, code, text) = send(&h, "/v1/messages", body).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "invalid_body", "{text}");
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}

#[tokio::test]
async fn a_top_level_member_outside_the_named_ones_carried_twice_is_refused_for_its_shape() {
    let up = FakeUpstream::start(vec![ok_rule()]).await;
    let h = harness_restricted_to(&up, "claude-sonnet-4-5").await;
    // The second `messages` stands behind other members, so a refusal that names the first key of the walk names
    // `model` and fails the read of the name.
    let body = concat!(
        r#"{"model":"claude-sonnet-4-5","messages":[],"max_tokens":8,"#,
        r#""metadata":{"user_id":"{\"device_id\":\"test-device\",\"account_uuid\":\"\",\"session_id\":\"s1\"}"},"#,
        r#""messages":[]}"#
    );
    let (status, code, text) = send(&h, "/v1/messages", body).await;
    assert_eq!(status, 400, "{text}");
    assert_eq!(code, "body_shape", "{text}");
    assert!(
        // The wire body is JSON, so the message's own embedded quotes are backslash-escaped in it.
        text.contains(r#"top-level member \"messages\" more than once"#),
        "{text}"
    );
    assert!(up.requests().is_empty(), "nothing reached the upstream");
    up.shutdown().await;
}
