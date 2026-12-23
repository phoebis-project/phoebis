//! The evaluation of a key's guardrails and the refusal of a request that one blocks, for the paragraph "Then every
//! guardrail" of the section "Admission" of `docs/site/relay.md`.

use std::sync::Arc;

use axum::http::HeaderMap;
use phoebis_bus::Kind;
use phoebis_guardrails::{evaluate_all, CompiledGuardrail, Evaluation, HeaderLookup, RequestFacts};
use phoebis_routing::{
    ChainFacts, LaneFacts, RefusalFacts, RefusedRequest, RegistrySnapshot, RequestFlags,
};

use super::{Identified, Relay, LOG_TARGET};
use crate::casing::OriginalHead;
use crate::errors::{relay_failure, Failure, GUARDRAIL_BLOCKED};
use crate::facts::ClientHints;
use crate::headers::{sent_lines, values_named};
use crate::identity::RequestIdentity;
use crate::RelayError;

/// The live request's headers as the guardrail evaluator reads them: each line under a name among the lines that the
/// outbound head is built from, absent where the request carries none, and never unknown.
struct HeaderMapLookup<'a>(Vec<(&'a str, &'a str)>);

impl<'a> HeaderMapLookup<'a> {
    fn new(caller: &'a HeaderMap, original: Option<&'a OriginalHead>) -> Self {
        HeaderMapLookup(sent_lines(caller, original))
    }
}

impl HeaderLookup for HeaderMapLookup<'_> {
    fn values(&self, name: &str) -> Option<Vec<&str>> {
        Some(values_named(&self.0, name).collect())
    }
}

/// The guardrails of `set` that match the request, and the first enforcing one among them.
pub(super) fn evaluation(
    set: &[Arc<CompiledGuardrail>],
    kind: Kind,
    headers: &HeaderMap,
    original: Option<&OriginalHead>,
    hints: &ClientHints,
    identity: &RequestIdentity,
    tree: Option<&serde_json::Value>,
) -> Evaluation {
    // A probe is the router's own traffic and is never evaluated, and a key without guardrails builds no facts.
    if kind == Kind::Probe || set.is_empty() {
        return Evaluation::default();
    }
    let lookup = HeaderMapLookup::new(headers, original);
    let user_agent = crate::identity::user_agent_of(headers).map(phoebis_bus::user_agent_cut);
    let request = RequestFacts {
        kind: kind.as_str(),
        request_class: hints.request_class.as_deref(),
        agent_type: hints.agent_type.as_deref(),
        client: identity.client.as_str(),
        model: &identity.canonical_model,
        user_agent,
        headers: &lookup,
        body: tree,
    };
    evaluate_all(set.iter().map(Arc::as_ref), &request)
}

impl Relay {
    /// Refuses a request that the guardrail with the id `blocked` blocks, with the debug line and the refusal's record
    /// as the request's one decision.
    pub(super) fn judge_block(
        &self,
        request: &Identified<'_>,
        snapshot: &RegistrySnapshot,
        blocked: Option<&str>,
    ) -> Result<(), Failure> {
        let Some(id) = blocked else {
            return Ok(());
        };
        let Identified {
            client_version,
            hints,
            identity,
            key,
            trace,
            ..
        } = *request;
        // The routes refuse a name that carries one of the client's phrases, but a stored row can predate that
        // rule. "model:" or "OAuth token has been revoked" in a 403's message would start the client's own
        // handling, so the id stands in for a stored name that carries any phrase of the list.
        let name = snapshot
            .guardrails()
            .name_of(id)
            .filter(|name| phoebis_guardrails::client_phrase(name).is_none())
            .unwrap_or(id)
            .to_string();
        tracing::debug!(
            target: LOG_TARGET,
            request_id = %trace.request_id,
            key = %key.id,
            guardrail = %id,
            "a guardrail blocked the request"
        );
        // Unlike the auth, body, route and client-gate faults, which the relay answers before it parses the
        // request or resolves a key, a block holds the facts a decision record needs, so it records one as the
        // drift and contract refusals do. The record is try-sent, so a full router queue drops it rather than
        // delaying the 403.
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
                request_class: hints.request_class.clone(),
                canonical_model: identity.canonical_model.clone(),
                lane: LaneFacts::default(),
                flags: RequestFlags {
                    count: trace.kind == Kind::CountTokens,
                    probe: trace.kind == Kind::Probe,
                    ..RequestFlags::default()
                },
                chain: ChainFacts::default(),
                attempted: Vec::new(),
                holds: Vec::new(),
                client: identity.class,
                client_version: client_version.map(str::to_string),
            },
            RefusalFacts {
                kind: "guardrail",
                code: GUARDRAIL_BLOCKED,
                reason: name.clone(),
            },
        );
        Err(relay_failure(&RelayError::GuardrailBlocked { name }))
    }
}
