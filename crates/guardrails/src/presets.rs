use std::sync::LazyLock;

use crate::condition::{Condition, GuardrailMode, Operator, Selector, Subject};

pub struct Preset {
    pub id: &'static str,
    pub version: u32,
    pub name: &'static str,
    pub description: &'static str,
    pub measured_on: &'static str,
    pub suggested_mode: GuardrailMode,
    pub conditions: Vec<Condition>,
}

// A shipped entry's conditions are never edited: a change to them is a new entry with the next version, since a
// stamped guardrail compares its conditions against the version it was created from. A create copies the name and the
// suggested mode from the entry that it stamps and never compares them, and the description and the measured range are
// the listing's text, which reads the current entry, so these fields are edited in place.
static PRESETS: LazyLock<Vec<Preset>> = LazyLock::new(|| {
    vec![
        Preset {
            id: "subagent-status-summary",
            version: 1,
            name: "Subagent status summary",
            description: concat!(
                "Claude Code forks each running subagent's whole conversation every 30 seconds to ask for a status ",
                "line of three to five words. Each fork reads the subagent's full cached context for about 24 output ",
                "tokens. From Claude Code 2.1.318, setting CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1 in the ",
                "client's environment turns the forks off. Blocking the forks leaves the Agent tool's status line ",
                "static and changes nothing else.",
            ),
            measured_on: "Claude Code 2.1.296 to 2.1.302",
            suggested_mode: GuardrailMode::Observe,
            conditions: vec![
                Condition {
                    subject: Subject::RequestClass,
                    operator: Operator::Equals,
                    value: Some("auxiliary".to_string()),
                    name: None,
                    path: None,
                    selector: None,
                },
                Condition {
                    subject: Subject::Body,
                    operator: Operator::Present,
                    value: None,
                    name: None,
                    path: Some("tools".to_string()),
                    selector: None,
                },
                Condition {
                    subject: Subject::Message,
                    operator: Operator::Matches,
                    value: Some("^Describe your most recent action in 3-5 words".to_string()),
                    name: None,
                    path: None,
                    selector: Some(Selector::LastUser),
                },
            ],
        },
        Preset {
            id: "subagent-status-summary",
            version: 2,
            name: "Subagent status summary",
            description: concat!(
                "Claude Code asks for a status line of three to five words for each running subagent, in one of two ",
                "forms. The long form forks the subagent's whole conversation every 30 seconds, and each fork reads ",
                "the subagent's full cached context for about 24 output tokens. The short form of Claude Code 2.1.345 ",
                "and later is a request of its own on claude-haiku-5-5 with short notes on the agent's recent steps, ",
                "which the client sends at each 30-second tick whose notes changed. From Claude Code 2.1.318, setting ",
                "CLAUDE_CODE_DISABLE_AGENT_PROGRESS_SUMMARIES=1 in the client's environment turns the forks off. ",
                "Blocking the forks leaves the Agent tool's status line static and changes nothing else.",
            ),
            measured_on: "Claude Code 2.1.296 to 2.1.302 and 2.1.350",
            suggested_mode: GuardrailMode::Observe,
            conditions: vec![
                Condition {
                    subject: Subject::RequestClass,
                    operator: Operator::Equals,
                    value: Some("auxiliary".to_string()),
                    name: None,
                    path: None,
                    selector: None,
                },
                Condition {
                    subject: Subject::Body,
                    operator: Operator::Present,
                    value: None,
                    name: None,
                    path: Some("tools".to_string()),
                    selector: None,
                },
                // The client's other auxiliary calls with an empty tools array carry the conversation's text, which
                // can quote either sentence, so each form is anchored at the text's start.
                Condition {
                    subject: Subject::Message,
                    operator: Operator::Matches,
                    value: Some(
                        r"^(Describe your most recent action in 3-5 words|<task>[\s\S]*\nDescribe the agent's most recent action in 3-5 words)"
                            .to_string(),
                    ),
                    name: None,
                    path: None,
                    selector: Some(Selector::LastUser),
                },
            ],
        },
        Preset {
            id: "prompt-suggestion",
            version: 1,
            name: "Prompt suggestion",
            description: concat!(
                "In an interactive session Claude Code forks the main thread's whole conversation to predict what ",
                "the user types next and shows the answer in the input. Each fork reads the thread's full cached ",
                "context for about seven output tokens. The setting promptSuggestionEnabled turns the feature off ",
                "on one machine.",
            ),
            measured_on: "Claude Code 2.1.296 to 2.1.301",
            suggested_mode: GuardrailMode::Observe,
            conditions: vec![
                Condition {
                    subject: Subject::RequestClass,
                    operator: Operator::Equals,
                    value: Some("auxiliary".to_string()),
                    name: None,
                    path: None,
                    selector: None,
                },
                Condition {
                    subject: Subject::Body,
                    operator: Operator::Present,
                    value: None,
                    name: None,
                    path: Some("tools".to_string()),
                    selector: None,
                },
                Condition {
                    subject: Subject::Message,
                    operator: Operator::Matches,
                    value: Some("^\\[SUGGESTION MODE: Suggest what the user might naturally type next".to_string()),
                    name: None,
                    path: None,
                    selector: Some(Selector::LastUser),
                },
            ],
        },
        Preset {
            id: "away-recap",
            version: 1,
            name: "Away recap",
            description: concat!(
                "When the user steps away and comes back, Claude Code forks the main thread's whole conversation ",
                "to ask for a recap of the session in under 40 words. Each fork reads the thread's full cached ",
                "context for about 90 output tokens. The setting awaySummaryEnabled turns the feature off on one ",
                "machine.",
            ),
            measured_on: "Claude Code 2.1.296 to 2.1.301",
            suggested_mode: GuardrailMode::Observe,
            conditions: vec![
                Condition {
                    subject: Subject::RequestClass,
                    operator: Operator::Equals,
                    value: Some("auxiliary".to_string()),
                    name: None,
                    path: None,
                    selector: None,
                },
                Condition {
                    subject: Subject::Body,
                    operator: Operator::Present,
                    value: None,
                    name: None,
                    path: Some("tools".to_string()),
                    selector: None,
                },
                Condition {
                    subject: Subject::Message,
                    operator: Operator::Matches,
                    value: Some("^The user stepped away and is coming back\\. Recap in under 40 words".to_string()),
                    name: None,
                    path: None,
                    selector: Some(Selector::LastUser),
                },
            ],
        },
    ]
});

pub fn presets() -> &'static [Preset] {
    &PRESETS
}

impl Preset {
    /// The newest version of `id` in `table`, the shipped presets in production.
    pub fn current<'t>(table: &'t [Preset], id: &str) -> Option<&'t Preset> {
        table
            .iter()
            .filter(|preset| preset.id == id)
            .max_by_key(|preset| preset.version)
    }

    pub fn at(id: &str, version: u32) -> Option<&'static Preset> {
        presets()
            .iter()
            .find(|preset| preset.id == id && preset.version == version)
    }
}
