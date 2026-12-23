//! The restoration's facts and the refusal of a drifted client, for the sentence "The drift checks judge the billing
//! stamp and the version suffix once" of the section "Admission" of `docs/site/relay.md`.

use axum::http::HeaderMap;
use phoebis_bus::Kind;
use phoebis_cch::{Stamp, TopLevelMembers};
use phoebis_routing::{ChainFacts, LaneFacts, RefusalFacts, RefusedRequest, RequestFlags};
use phoebis_store::ApiKeyRow;

use super::answer::LocalRefusal;
use super::trace::Trace;
use super::{user_agent, Identified, Probe, Relay, LOG_TARGET};
use crate::body::{drift_of, stamp_of, version_drift, VersionCheck};
use crate::errors::{drift_words, relay_failure};
use crate::facts::{AttributionLine, BodyFacts};
use crate::identity::{restores_prev_req, RequestIdentity};
use crate::memory::MemoryKey;
use crate::stream::TurnClass;
use crate::{DriftKind, RelayError};

/// The restoration facts computed once at admission: the client version the wire already named, the
/// version-suffix code units, the prompt id the client's header names, and where the previous request id comes from.
/// An inference's id is not here because it is per-account, looked up in the failover loop against the account each
/// attempt actually tries. A probe's is the value that its marker carries, and the probe reads no session memory for
/// it, since the answer of its turn recorded the turn's own request id on the account.
pub(super) struct RestoreContext {
    cli_version: String,
    /// Whether this request takes the `x-claude-1p-request-class` line of the pinned build's first-party head, by its
    /// class and its client's version. Each leg writes it where its account has not refused it.
    pub(super) request_class_header: bool,
    /// Whether this request takes the `tool-provenance-2026-10-26` beta of the pinned build's first-party head, by its
    /// class and its client's version. Each OAuth leg writes it where its account has not refused it.
    pub(super) tool_provenance_beta: bool,
    prompt_units: Vec<[u16; 3]>,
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
const TOOL_PROVENANCE_FROM: [u32; 3] = [2, 1, 318];
const FIRST_PARTY_REQUEST_CLASS_FROM: [u32; 3] = [2, 1, 325];

/// Whether `version` names `bound` or a later build, read by the numbers between the dots of its release part, the
/// text up to its first `-`. A part that does not parse as a number reads as earlier.
fn from_build(version: &str, bound: [u32; 3]) -> bool {
    let release = version
        .split_once('-')
        .map_or(version, |(release, _)| release);
    release
        .split('.')
        .map(|part| part.parse::<u32>().ok())
        .ge(bound.map(Some))
}

impl Relay {
    /// The session memory's key of an inference, its entry restored and touched, and what the legs restore from.
    pub(super) async fn restoration(
        &self,
        request: &Identified<'_>,
        facts: &BodyFacts,
        probe: Option<&Probe>,
        class: TurnClass,
    ) -> (Option<MemoryKey>, Option<RestoreContext>) {
        let Identified {
            client_version,
            headers,
            hints,
            identity,
            key,
            trace,
        } = *request;
        // A separate field from `Admitted::restore`: every client inference request of a conversation gets one, because
        // the diagnostics member the option forces names the previous answer in that conversation whoever sent it.
        // Keyed on the client's own session id, which the contract guarantees of an inference request. The key is an
        // inference's alone. A probe is no turn of its conversation, so it reads nothing under the key and leaves the
        // entry as its turn left it, and its answer is never remembered: the id that the probe was given belongs to the
        // turn it replayed, and recording it would make the next real turn name a probe. A count_tokens request has no
        // slot for either, so it is neither read nor remembered. Dispatch reads the key to look up the previous request
        // id per account, and the response half writes the upstream's `request-id` and message id back under it. What
        // lands on the billing line stays gated on `Admitted::restore` being `Some`.
        let memory_key = match trace.kind {
            Kind::Inference => identity.session_id.as_deref().map(|session| {
                MemoryKey::for_session(&key.id, key.created_at, session, &identity.agent_id)
            }),
            _ => None,
        };
        // The one store read of the request path, ahead of the entry's write: a miss after a restart or an
        // eviction is filled from tier 2 here, on the blocking pool, so no worker blocks on SQLite for it, and the
        // write lands on the restored entry, so the leg's lookup of the previous request id finds it.
        if let Some(key) = memory_key.as_ref() {
            self.memory.restore(key, trace.received_at).await;
        }
        // Claude Code's inference requests and their probes alone: a probe replays its turn's head and body, so it is
        // read by the same rules and leaves with what the upstream saw on the turn. A token count has no line to
        // fill, and a body without the block is relayed as sent and gets no client request id either. The contract
        // admitted the version, so it lands in the line as the client spelled it.
        let restore = match client_version {
            Some(version)
                if matches!(trace.kind, Kind::Inference | Kind::Probe)
                    && facts.line == AttributionLine::Present =>
            {
                // An inference looks the value up per account in the failover loop. A probe takes the value that its
                // marker carries and reads no session memory, since the answer of its turn recorded the turn's own
                // request id on the account, and the class rule is not read for it, since the turn's leg applied the
                // rule before it wrote the value.
                let prev_req = match probe {
                    Some(probe) => probe
                        .prev_req
                        .clone()
                        .map_or(PrevReqSource::Off, PrevReqSource::Kept),
                    None if restores_prev_req(hints.request_class.as_deref(), headers) => {
                        PrevReqSource::Memory
                    }
                    None => PrevReqSource::Off,
                };
                if let Some(key) = memory_key.as_ref() {
                    self.memory
                        .touch(key, hints.prompt_id.as_deref(), trace.received_at);
                }
                // The recorded first-party heads show both items on a request of the class `main` alone, and the
                // other classes pair the header with values that the request does not give.
                let main = class == TurnClass::Main;
                Some(RestoreContext {
                    cli_version: version.to_string(),
                    request_class_header: main
                        && from_build(version, FIRST_PARTY_REQUEST_CLASS_FROM),
                    tool_provenance_beta: main && from_build(version, TOOL_PROVENANCE_FROM),
                    prompt_units: facts.prompt_units.clone(),
                    prompt_id: hints.prompt_id.clone(),
                    prev_req,
                })
            }
            _ => None,
        };
        (memory_key, restore)
    }

    /// Whether the client stamped a hash that the check verified, or the refusal of a drift.
    pub(super) fn judge_drift(
        &self,
        request: &Identified<'_>,
        members: &TopLevelMembers<'_>,
        raw: &[u8],
        facts: &BodyFacts,
        restore: Option<&RestoreContext>,
    ) -> Result<bool, LocalRefusal> {
        let unreadable = |error: RelayError| LocalRefusal::from(relay_failure(&error));
        // The stamp and the suffix depend on the body, the client's version and the prompt units alone, so both are
        // judged once here, after the key's client and model checks and before any account is selected; a leg never
        // meets them, and the refusal's row keeps the model, the session and the agent. The hash goes first, so a
        // stamp only the decoded walk reaches is refused before the suffix's stamp gate reads past it. Only a
        // stamped line is judged for its suffix; a reduced-shape line has its missing fields restored instead.
        let stamp = stamp_of(members).map_err(unreadable)?;
        let stamped = !matches!(stamp, Stamp::None);
        let client_hash = stamp.is_client_hash();
        let drifted = drift_of(raw, stamp).map_err(unreadable)?.or_else(|| {
            let context = restore.filter(|_| stamped)?;
            version_drift(
                facts.cc_version.as_deref(),
                VersionCheck {
                    client_version: &context.cli_version,
                    prompt_units: &context.prompt_units,
                },
            )
        });
        match drifted {
            Some(kind) => Err(self.drift_refusal(
                kind,
                facts.resumed,
                request.headers,
                request.trace,
                request.key,
                request.identity,
                request.client_version,
            )),
            None => Ok(client_hash),
        }
    }

    /// A client-drift refusal with its trigger, the warn that tells the operator whether a re-pin cures it, and the
    /// refusal's record as the request's one decision. The record is try-sent, so a full router queue drops it
    /// rather than delaying the 403. A moved client is cured by the re-pin, so a hash drift and a resumed body's
    /// suffix warn with it, and a suffix on a conversation that was not resumed warns with its refusal's condition,
    /// that a re-pin does not help where the session's main turns pass. A resumed body warns `resume` and its suffix
    /// refusal's words name the resume, so the operator sees the refused conversation was a resumed one.
    #[allow(clippy::too_many_arguments)]
    fn drift_refusal(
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
