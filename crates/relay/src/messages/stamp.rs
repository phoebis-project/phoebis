//! The restoration's facts and the refusal of a drifted client, for the sentence "The drift checks judge the billing
//! stamp and the version suffix once" of the section "Admission" of `docs/site/relay.md`.

use axum::http::HeaderMap;
use phoebis_routing::{ChainFacts, LaneFacts, RefusalFacts, RefusedRequest, RequestFlags};
use phoebis_store::ApiKeyRow;

use super::answer::LocalRefusal;
use super::trace::Trace;
use super::{user_agent, Relay, LOG_TARGET};
use crate::errors::{drift_words, relay_failure};
use crate::identity::RequestIdentity;
use crate::{DriftKind, RelayError};

/// The restoration facts computed once at admission: the client version the wire already named, the
/// version-suffix code units, the prompt id the client's header names, and where the previous request id comes from.
/// An inference's id is not here because it is per-account, looked up in the failover loop against the account each
/// attempt actually tries. A probe's is the value that its marker carries, and the probe reads no session memory for
/// it, since the answer of its turn recorded the turn's own request id on the account.
pub(super) struct RestoreContext {
    pub(super) cli_version: String,
    /// Whether this request takes the `x-claude-1p-request-class` line of the pinned build's first-party head, by its
    /// class and its client's version. Each leg writes it where its account has not refused it.
    pub(super) request_class_header: bool,
    /// Whether this request takes the `tool-provenance-2026-10-26` beta of the pinned build's first-party head, by its
    /// class and its client's version. Each OAuth leg writes it where its account has not refused it.
    pub(super) tool_provenance_beta: bool,
    pub(super) prompt_units: Vec<[u16; 3]>,
    pub(super) prompt_id: Option<String>,
    /// Where the leg's `cc_prev_req` value comes from, read once at admission: the session memory on an inference of
    /// a class that takes the field (the conversation classes and the conversation-shaped forks), the marker's value on
    /// a probe, and nowhere on each other request.
    pub(super) prev_req: PrevReqSource,
}

/// Where a leg's restoration takes its `cc_prev_req` value from.
pub(super) enum PrevReqSource {
    /// The session memory's previous request on the leg's account: an inference whose class takes the field.
    Memory,
    /// The value that the leg of a probe's turn wrote on the holder, from the probe's marker.
    Kept(String),
    /// No value: an inference whose class takes no field, and a probe whose turn's leg wrote none.
    Off,
}

// Each bound is the first build whose first-party head the captures show with the item. The builds from 2.1.311 to
// 2.1.317, and from 2.1.319 to 2.1.324 for the header, are not on record, so a build that sent an item first can stand
// before its bound.
pub(super) const TOOL_PROVENANCE_FROM: [u32; 3] = [2, 1, 318];
pub(super) const FIRST_PARTY_REQUEST_CLASS_FROM: [u32; 3] = [2, 1, 325];

/// Whether `version` names `bound` or a later build, read by the numbers between the dots of its release part, the
/// text up to its first `-`. A part that does not parse as a number reads as earlier.
pub(super) fn from_build(version: &str, bound: [u32; 3]) -> bool {
    let release = version
        .split_once('-')
        .map_or(version, |(release, _)| release);
    release
        .split('.')
        .map(|part| part.parse::<u32>().ok())
        .ge(bound.map(Some))
}

impl Relay {
    /// A client-drift refusal with its trigger, the warn that tells the operator whether a re-pin cures it, and the
    /// refusal's record as the request's one decision. The record is try-sent, so a full router queue drops it
    /// rather than delaying the 403. A moved client is cured by the re-pin, so a hash drift and a resumed body's
    /// suffix warn with it, and a suffix on a conversation that was not resumed warns with its refusal's condition,
    /// that a re-pin does not help where the session's main turns pass. A resumed body warns `resume` and its suffix
    /// refusal's words name the resume, so the operator sees the refused conversation was a resumed one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn drift_refusal(
        &self,
        kind: DriftKind,
        resumed: bool,
        headers: &HeaderMap,
        trace: &Trace,
        key: &ApiKeyRow,
        identity: &RequestIdentity,
        client_version: Option<&str>,
    ) -> LocalRefusal {
        let advice = drift_words(kind, resumed).1;
        tracing::warn!(
            target: LOG_TARGET,
            drift = %kind.as_str(),
            user_agent = ?user_agent(headers),
            profile = %self.profile_name,
            resume = resumed,
            "a caller stamped a billing line this build cannot reproduce. {advice}",
        );
        self.router.record_refusal(
            RefusedRequest {
                request_id: trace.request_id.clone(),
                attempt: 1,
                seq: 1,
                at: (self.clock)(),
                key_id: key.id.clone(),
                key_generation: key.created_at,
                agent_id: identity.agent_id.clone(),
                parent_agent_id: None,
                session_id: identity.session_id.clone(),
                request_class: None,
                canonical_model: identity.canonical_model.clone(),
                lane: LaneFacts::default(),
                flags: RequestFlags::default(),
                chain: ChainFacts::default(),
                attempted: Vec::new(),
                holds: Vec::new(),
                client: identity.class,
                client_version: client_version.map(str::to_string),
            },
            RefusalFacts {
                kind: "client",
                code: "drift",
                reason: kind.as_str().to_string(),
            },
        );
        LocalRefusal {
            failure: relay_failure(&RelayError::ClientDrift { kind, resumed }),
            client_drift: Some(kind),
            client_contract: None,
        }
    }
}
