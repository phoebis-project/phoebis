//! The refusal of a request that breaks the client contract, for the paragraph "The candidates are resolved" of the
//! section "Admission" of `docs/site/relay.md`.

use axum::http::HeaderMap;
use phoebis_bus::Kind;
use phoebis_routing::{ChainFacts, LaneFacts, RefusalFacts, RefusedRequest, RequestFlags};
use phoebis_store::ApiKeyRow;

use super::answer::LocalRefusal;
use super::trace::Trace;
use super::{user_agent, Relay, LOG_TARGET};
use crate::errors::relay_failure;
use crate::identity::RequestIdentity;
use crate::{ContractItem, HeaderFault, RelayError};

/// What the contract refuses a request for: an item that it lacks, or a header that takes one value, which it carries
/// in the fault's form.
pub(super) enum ContractBreach {
    Item(ContractItem),
    Header(&'static str, HeaderFault),
}

impl Relay {
    /// A contract refusal with its breach, the warn that tells the operator which environment line the client lacks or
    /// which header that takes one value it sent in a form the router refuses, and the refusal's record as the
    /// request's one decision. The item, or the header fault's word, is the refusal's reason and the request row's
    /// `client_contract`. The record keeps the class the request named, so the routing log shows it, and is try-sent
    /// as the drift's is.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn contract_refusal(
        &self,
        breach: ContractBreach,
        headers: &HeaderMap,
        trace: &Trace,
        key: &ApiKeyRow,
        identity: &RequestIdentity,
        request_class: Option<&str>,
        client_version: Option<&str>,
    ) -> LocalRefusal {
        let (reason, failure) = match breach {
            ContractBreach::Item(item) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    item = %item,
                    user_agent = ?user_agent(headers),
                    key = %key.id,
                    "a Claude Code client sent a request without the {item} the router requires. \
                     Read the client page for the environment block",
                );
                (
                    item.word(),
                    relay_failure(&RelayError::ClientContract { item }),
                )
            }
            ContractBreach::Header(header, fault) => {
                tracing::warn!(
                    target: LOG_TARGET,
                    header = %header,
                    fault = %fault.reason(),
                    user_agent = ?user_agent(headers),
                    key = %key.id,
                    "a Claude Code client sent a request with a header that takes one value in a form the router \
                     refuses",
                );
                (
                    fault.reason(),
                    relay_failure(&RelayError::ClientHeader { header, fault }),
                )
            }
        };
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
                request_class: request_class.map(str::to_string),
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
                kind: "client",
                code: "contract",
                reason: reason.to_string(),
            },
        );
        LocalRefusal {
            failure,
            client_drift: None,
            client_contract: Some(reason),
        }
    }
}
