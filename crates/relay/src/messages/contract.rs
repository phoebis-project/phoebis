//! The candidates of a request, the client contract and the form of `metadata.user_id`, for the paragraph "The
//! candidates are resolved" of the section "Admission" of `docs/site/relay.md`.

use axum::http::HeaderMap;
use phoebis_bus::Kind;
use phoebis_routing::{
    resolve, Candidate, ChainFacts, LaneFacts, RefusalFacts, RefusedRequest, RegistrySnapshot,
    RequestFlags, ResolveError,
};
use phoebis_store::ApiKeyRow;

use super::answer::LocalRefusal;
use super::trace::Trace;
use super::{user_agent, Identified, Relay, LOG_TARGET};
use crate::body::{RepeatedMember, UserIdForm};
use crate::errors::{relay_failure, Failure, MODEL_NOT_ALLOWED};
use crate::facts::BodyFacts;
use crate::identity::{contract_gap, single_value_fault, RequestIdentity};
use crate::{BodyMember, ContractItem, HeaderFault, RelayError};

/// What the contract refuses a request for: an item that it lacks, or a header that takes one value, which it carries
/// in the fault's form.
enum ContractBreach {
    Item(ContractItem),
    Header(&'static str, HeaderFault),
}

/// The members of the key's pool, refused where the model rules do not allow the request's model.
pub(super) fn candidates(
    snapshot: &RegistrySnapshot,
    key: &ApiKeyRow,
    identity: &RequestIdentity,
) -> Result<Vec<Candidate>, Failure> {
    resolve(
        snapshot,
        key,
        &identity.canonical_model,
        &identity.folded_model,
    )
    .map_err(|ResolveError::ModelNotAllowed| MODEL_NOT_ALLOWED)
}

/// Refuses an inference request whose `metadata.user_id` departs from the client's form.
pub(super) fn judge_user_id(identity: &RequestIdentity, kind: Kind) -> Result<(), Failure> {
    // The contract refuses a `metadata.user_id` whose text is no object, or an object read to its end with no key
    // at its top level, and each other departure from the client's form is refused here, before an account is
    // chosen: the splice edits the search's one match, so a second key would travel as the caller wrote it beside
    // the account's credential, and a match at another place or a span that is not the whole value would have the
    // splice write over other bytes.
    let departure = match identity.user_id {
        UserIdForm::RepeatedKey => Some(BodyMember::Repeated(RepeatedMember::AccountUuid)),
        UserIdForm::Departs => Some(BodyMember::UserIdForm),
        UserIdForm::Stock | UserIdForm::NoKey => None,
    };
    match departure.filter(|_| kind == Kind::Inference) {
        Some(member) => Err(relay_failure(&RelayError::BodyShape(member))),
        None => Ok(()),
    }
}

impl Relay {
    /// Refuses a request that lacks an item of the contract or carries a header that takes one value in a refused form.
    pub(super) fn judge_contract(
        &self,
        request: &Identified<'_>,
        facts: &BodyFacts,
    ) -> Result<(), LocalRefusal> {
        let Identified {
            client_version,
            headers,
            hints,
            identity,
            key,
            trace,
        } = *request;
        // The contract: a Claude Code request carries what the router reads of it, or is refused before an account
        // is chosen. The gate answered any other client before the body was read, so no class is judged here. After
        // resolve, so a refused model is answered first, and before the drift checks, so a missing line is never a
        // drift. Every kind is judged for the version and the session header, and an inference request for the
        // other five items too. Behind the items every kind is judged for the headers that take one value: the earlier
        // steps read the hints, the ids and the client's class off a header's first line and read a value outside
        // visible ASCII as absent, so a request that repeats such a header or sends such a value is refused rather
        // than relayed under facts read apart from what it carries. Standing behind each earlier refusal, the check
        // leaves the code of each request that one of them refuses.
        let breach = contract_gap(headers, identity, facts, hints, client_version, trace.kind)
            .map(ContractBreach::Item)
            .or_else(|| {
                single_value_fault(headers)
                    .map(|(header, fault)| ContractBreach::Header(header, fault))
            });
        match breach {
            Some(breach) => Err(self.contract_refusal(
                breach,
                headers,
                trace,
                key,
                identity,
                hints.request_class.as_deref(),
                client_version,
            )),
            None => Ok(()),
        }
    }

    /// A contract refusal with its breach, the warn that tells the operator which environment line the client lacks or
    /// which header that takes one value it sent in a form the router refuses, and the refusal's record as the
    /// request's one decision. The item, or the header fault's word, is the refusal's reason and the request row's
    /// `client_contract`. The record keeps the class the request named, so the routing log shows it, and is try-sent
    /// as the drift's is.
    #[allow(clippy::too_many_arguments)]
    fn contract_refusal(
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
