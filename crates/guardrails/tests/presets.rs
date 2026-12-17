use std::collections::BTreeMap;

use phoebis_guardrails::{
    evaluate, presets, CompiledGuardrail, GuardrailAction, GuardrailMode, HeaderLookup, Preset,
    RequestFacts, Verdict,
};
use serde_json::{json, Value};

const FORK: &str = include_str!("fixtures/subagent_summary_fork.json");
const SHORT: &str = include_str!("fixtures/subagent_summary_short.json");
const SUGGESTION: &str = include_str!("fixtures/prompt_suggestion_fork.json");
const RECAP: &str = include_str!("fixtures/away_recap_fork.json");
const CLASSIFIER: &str = include_str!("fixtures/auto_mode_classifier.json");

struct NoHeaders;

impl HeaderLookup for NoHeaders {
    fn values(&self, _name: &str) -> Option<Vec<&str>> {
        Some(Vec::new())
    }
}

fn auxiliary(body: &Value) -> RequestFacts<'_> {
    RequestFacts {
        kind: "inference",
        request_class: Some("auxiliary"),
        agent_type: None,
        client: "claude-code/cli",
        model: "claude-opus-5",
        user_agent: Some("claude-cli/2.1.300 (external, cli)"),
        headers: &NoHeaders,
        body: Some(body),
    }
}

fn compiled(preset: &Preset) -> CompiledGuardrail {
    CompiledGuardrail::compile(
        preset.id,
        preset.name,
        preset.suggested_mode,
        GuardrailAction::Block,
        &preset.conditions,
    )
    .unwrap_or_else(|error| panic!("{} version {} compiles: {error}", preset.id, preset.version))
}

#[test]
fn every_preset_of_every_version_checks_and_compiles_under_the_size_limit() {
    assert!(!presets().is_empty());
    for preset in presets() {
        for (index, condition) in preset.conditions.iter().enumerate() {
            if let Err(reason) = condition.check() {
                panic!(
                    "{} version {} conditions[{index}]: {reason}",
                    preset.id, preset.version
                );
            }
        }
        compiled(preset);
    }
}

#[test]
fn versions_of_one_id_are_distinct_and_ascending_and_an_unknown_id_answers_nothing() {
    let mut versions: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    for preset in presets() {
        versions.entry(preset.id).or_default().push(preset.version);
    }
    for (id, stamped) in &versions {
        assert!(
            stamped.windows(2).all(|pair| pair[0] < pair[1]),
            "{id}: {stamped:?}"
        );
    }
    assert!(Preset::current(presets(), "not-a-preset").is_none());
    assert!(Preset::at("not-a-preset", 1).is_none());
}

#[test]
fn current_answers_the_highest_version_wherever_the_table_lists_it() {
    let version = |version: u32| Preset {
        id: "three-versions",
        version,
        name: "Three versions",
        description: "",
        measured_on: "",
        suggested_mode: GuardrailMode::Observe,
        conditions: Vec::new(),
    };
    // Neither the first nor the last listing holds the newest, so a first match, a last match and a lowest pick
    // each answer another version.
    let table = [version(1), version(3), version(2)];
    let current = Preset::current(&table, "three-versions").expect("the table holds the id");
    assert_eq!(current.version, 3);
}

#[test]
fn each_preset_matches_its_own_fork_fixture_and_none_of_the_other_bodies() {
    let body = |name: &'static str, text: &str| -> (&'static str, Value) {
        (
            name,
            serde_json::from_str(text).expect("the fixture parses"),
        )
    };
    let summary = body("subagent-status-summary", FORK);
    let short = body("short subagent-status-summary", SHORT);
    let suggestion = body("prompt-suggestion", SUGGESTION);
    let recap = body("away-recap", RECAP);
    let classifier = body("classifier", CLASSIFIER);
    // The client's other auxiliary calls with an empty tools array carry the conversation's text, which can quote the
    // short form's instruction.
    let quoting = (
        "quoting",
        json!({
            "tools": [],
            "messages": [{"role": "user", "content": [{"type": "text", "text": concat!(
                "Name this session from the conversation below.\n\nuser: The router logged this body:\n<task>\n",
                "Run three waits.\n</task>\n\nDescribe the agent's most recent action in 3-5 words using present ",
                "tense (-ing).\nWhy does no guardrail match it?",
            )}]}],
        }),
    );
    for (id, own, others) in [
        (
            "subagent-status-summary",
            vec![&summary, &short],
            vec![&suggestion, &recap, &classifier, &quoting],
        ),
        (
            "prompt-suggestion",
            vec![&suggestion],
            vec![&summary, &short, &recap, &classifier],
        ),
        (
            "away-recap",
            vec![&recap],
            vec![&summary, &short, &suggestion, &classifier],
        ),
    ] {
        let preset =
            Preset::current(presets(), id).unwrap_or_else(|| panic!("{id} is not in the table"));
        let guardrail = compiled(preset);
        for (name, body) in own {
            assert_eq!(
                evaluate(&guardrail, &auxiliary(body)),
                Verdict::Matched,
                "{id} on the {name} fork"
            );
        }
        for (name, body) in others {
            let verdict = evaluate(&guardrail, &auxiliary(body));
            assert!(
                matches!(verdict, Verdict::Unmatched { .. }),
                "{id} on the {name} body: {verdict:?}"
            );
        }
    }
}

// A guardrail stamped from version 1 holds version 1's conditions, so an edit of them in place turns it customized.
#[test]
fn the_summarys_version_1_still_matches_the_long_form_alone() {
    let version_1 =
        compiled(Preset::at("subagent-status-summary", 1).expect("the table keeps version 1"));
    let long: Value = serde_json::from_str(FORK).expect("the fixture parses");
    let short: Value = serde_json::from_str(SHORT).expect("the fixture parses");
    assert_eq!(evaluate(&version_1, &auxiliary(&long)), Verdict::Matched);
    assert!(matches!(
        evaluate(&version_1, &auxiliary(&short)),
        Verdict::Unmatched { .. }
    ));
}

// A create from a preset writes the preset's name past the route's name checks, so the table holds each name to them.
#[test]
fn every_presets_name_passes_the_create_routes_five_rules() {
    for preset in presets() {
        assert!(
            preset.name.len() <= 256,
            "{}: the name is {} bytes",
            preset.id,
            preset.name.len()
        );
        assert!(!preset.name.is_empty(), "{}: the name is empty", preset.id);
        assert!(
            !preset.name.to_lowercase().contains("prompt is too long"),
            "{}: the name carries the compaction sentence",
            preset.id
        );
        assert!(
            !preset.name.to_lowercase().contains("model:"),
            "{}: the name carries the client's model-access phrase",
            preset.id
        );
        assert!(
            !preset
                .name
                .to_lowercase()
                .contains("oauth token has been revoked"),
            "{}: the name carries the client's token-refresh phrase",
            preset.id
        );
    }
}
