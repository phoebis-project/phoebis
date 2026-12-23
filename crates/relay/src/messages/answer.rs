//! The answers that the relay builds itself.

use axum::http::HeaderMap;
use axum::response::Response;
use bytes::Bytes;
use phoebis_bus::{Outcome, RequestShape, ResponseFacts};
use phoebis_store::ApiKeyRow;
use phoebis_transport::TransportError;

use super::trace::{client_facts, Observed, Trace};
use super::{relay_outcome, with_outcome, Admitted, Identified, Relay, RelayOutcome};
use crate::chains::Chains;
use crate::errors::Failure;
use crate::facts::ClientHints;
use crate::identity::RequestIdentity;
use crate::stream::Cut;
use crate::DriftKind;

/// What a local refusal answers and files: the failure the caller is told, the client-drift trigger the request row
/// carries and the attention reader raises its condition from, and the contract's item or header fault the request
/// row names, each `None` for every other refusal.
pub(super) struct LocalRefusal {
    pub(super) failure: Failure,
    pub(super) client_drift: Option<DriftKind>,
    pub(super) client_contract: Option<&'static str>,
}

impl From<Failure> for LocalRefusal {
    fn from(failure: Failure) -> Self {
        LocalRefusal {
            failure,
            client_drift: None,
            client_contract: None,
        }
    }
}

impl Relay {
    /// Reads the ledger's standing for a request refused or admitted before any dial, once per request. `counts`
    /// is true at the ledger check alone, where a `behind` reading is a `ledger_behind` answer the ledger counts; a
    /// refusal of another kind reads without counting. Behind, the request's own facts go best-effort: a writer that
    /// stopped draining fills the bus queue behind its channel, and a refusal that waited there would hold its
    /// connection. A request admitted past the reading publishes durably, so a priced record never takes that path.
    pub(super) fn ledger_standing(&self, trace: &Trace, counts: bool) -> bool {
        let behind = self.ledger_behind(counts);
        if behind {
            trace.facts_best_effort();
        }
        behind
    }

    /// Whether the accounting source reads the ledger behind, `counts` as `ledger_standing` says. Without a source the
    /// ledger never stands behind.
    pub(crate) fn ledger_behind(&self, counts: bool) -> bool {
        self.accounting
            .as_ref()
            .is_some_and(|source| source(counts).behind)
    }

    /// A refusal with no body to observe: decided on the head before the read, on a read that ended without a
    /// whole body, or on a whole body refused before its parse. The observation carries the client facts the head
    /// alone gives. `key` is `None` for a refusal decided before a key was known.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn refused_before_body(
        &self,
        trace: &Trace,
        key: Option<&ApiKeyRow>,
        headers: &HeaderMap,
        capture_hours: u32,
        presented_retired: bool,
        failure: Failure,
        client_version: Option<&str>,
    ) -> Response {
        self.ledger_standing(trace, false);
        trace
            .observed(Observed {
                auto_mode: None,
                body: Bytes::new(),
                body_capture_hours: capture_hours,
                cache_marker: false,
                chains: &Chains::default(),
                client: client_facts(headers, &ClientHints::read(headers), None, None),
                fallback_digest: None,
                guardrail_id: None,
                guardrails: Vec::new(),
                headers,
                identity: None,
                inflated: false,
                keeps_body: capture_hours > 0,
                key,
                presented_retired,
                shape: RequestShape::default(),
                stream: false,
            })
            .await;
        self.refused(trace, 0, failure, key, None, client_version)
            .await
    }

    pub(super) async fn refused(
        &self,
        trace: &Trace,
        attempt: u8,
        refusal: impl Into<LocalRefusal>,
        key: Option<&ApiKeyRow>,
        identity: Option<&RequestIdentity>,
        client_version: Option<&str>,
    ) -> Response {
        let LocalRefusal {
            failure,
            client_drift,
            client_contract,
        } = refusal.into();
        let mut outcome = relay_outcome(
            trace,
            key,
            identity,
            "",
            0,
            attempt,
            false,
            client_version.map(str::to_string),
            None,
            None,
        );
        outcome.client_drift = client_drift;
        outcome.client_contract = client_contract;
        self.answer_failure(trace, failure, outcome).await
    }

    pub(super) async fn refused_admitted(
        &self,
        admitted: &Admitted<'_>,
        attempt: u8,
        refusal: impl Into<LocalRefusal>,
    ) -> Response {
        self.refused(
            admitted.trace,
            attempt,
            refusal,
            Some(admitted.key),
            Some(admitted.identity),
            Some(admitted.client_version),
        )
        .await
    }

    /// A refusal between the request's observation and its first selection, ahead of any wire attempt.
    pub(super) async fn refused_identified(
        &self,
        request: &Identified<'_>,
        refusal: impl Into<LocalRefusal>,
    ) -> Response {
        self.refused(
            request.trace,
            0,
            refusal,
            Some(request.key),
            Some(request.identity),
            request.client_version,
        )
        .await
    }

    /// A local failure's answer, the ledger filing the code of the same `Failure` the caller reads.
    pub(super) async fn answer_failure(
        &self,
        trace: &Trace,
        failure: Failure,
        mut outcome: RelayOutcome,
    ) -> Response {
        outcome.answered(failure.code, failure.class.outcome(outcome.attempt));
        self.answer(trace, failure.response(&trace.request_id), outcome)
            .await
    }

    /// A locally built answer: the outcome rides on the response for the accounting layer, and the completion
    /// is published with the status the response carries, which for a local refusal is the refusal's own. Built
    /// entirely in memory, so it carries no relayed chunks.
    pub(super) async fn answer(
        &self,
        trace: &Trace,
        response: Response,
        outcome: RelayOutcome,
    ) -> Response {
        trace
            .complete(
                &outcome,
                response.status().as_u16(),
                None,
                ResponseFacts::default(),
                None,
                None,
                None,
                None,
                None,
                None,
                0,
                None,
                (self.clock)(),
            )
            .await;
        with_outcome(response, outcome)
    }

    /// The relay's own 502 for an upstream response it could not read after the head: `upstream_stalled` when the
    /// upstream went silent past the idle bound, filed `stream_stalled`, `upstream_undecodable` for a coding the
    /// relay cannot read or a payload that does not decode, filed `stream_undecodable`, and `upstream_cut` for a cut
    /// connection, a body past its bound or a head whose length lines frame no body, filed `stream_cut`.
    pub(super) async fn unreadable(
        &self,
        trace: &Trace,
        error: &TransportError,
        outcome: RelayOutcome,
    ) -> Response {
        let cut = Cut::of(error);
        self.answer(
            trace,
            cut.failure().response(&outcome.request_id),
            unreachable_outcome(outcome, cut.code()),
        )
        .await
    }
}

/// The outcome of a request the relay answered with its own 502 after an upstream head it could not use: `code`
/// names how the response failed, not the head that never reached the caller.
fn unreachable_outcome(mut outcome: RelayOutcome, code: &str) -> RelayOutcome {
    outcome.answered(code, Outcome::Failed);
    outcome
}
