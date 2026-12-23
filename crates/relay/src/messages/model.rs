//! The canonical model and the place of a request in its conversation, for the paragraph "The model and the identity" of
//! the section "Admission" of `docs/site/relay.md`.

use phoebis_store::ApiKeyRow;

use super::Relay;
use crate::facts::{BodyFacts, ClientHints};
use crate::identity::{climb, RequestIdentity, PENDING_REPORT_WAIT};

impl Relay {
    /// The canonical model, the wait for the conversation's pending report and the climb.
    pub(super) async fn place_identity(
        &self,
        identity: &mut RequestIdentity,
        key: &ApiKeyRow,
        facts: &BodyFacts,
        hints: &ClientHints,
    ) {
        // The resolved name is substituted before anything downstream reads it, so the observed event, the
        // routing decision, and the ledger agree.
        identity.canonical_model = self.catalog.canonical_for(&identity.folded_model).await;
        // The previous answer's report may still sit in the router task's queue when the client's next turn
        // arrives within milliseconds; the climb reads the map directly, so it waits, bounded, for that report
        // to land.
        let boundaries = &facts.chains.message_boundaries[..];
        let applied = self.router.applied_report();
        if let Some(session_id) = identity.session_id.as_deref() {
            if let Some(seq) =
                self.pending_reports
                    .pending(&key.id, key.created_at, session_id, applied)
            {
                let deadline = tokio::time::Instant::now() + PENDING_REPORT_WAIT;
                if self.router.wait_for_report(seq, deadline).await {
                    self.pending_reports
                        .remove_if(&key.id, key.created_at, session_id, seq);
                }
            }
        }
        climb(
            identity,
            &key.id,
            key.created_at,
            boundaries,
            hints.request_class.as_deref(),
            &self.router,
        );
    }
}
