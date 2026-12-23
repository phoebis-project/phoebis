//! What an upstream head and a failover tell the router task.

use phoebis_bus::CooldownSet;
use phoebis_routing::{
    latest_full_reset, EvidenceSource, Generations, OverageEvidence, PinRef, Report,
};
use phoebis_store::{
    AccountKind, AccountRow, AccountState, CooldownRow, CooldownScope, StateCause,
};
use phoebis_transport::response::ResponseHead;

use super::Relay;
use crate::classify::{Cooldown, Scope};
use crate::ratelimit::{head_sample, HeadReading, UnifiedHeaders};

/// The row a verdict's scope cools, a model scope naming the request's canonical model.
fn cooldown_scope(scope: Scope, canonical_model: &str) -> CooldownScope {
    match scope {
        Scope::Account => CooldownScope::Account,
        Scope::Fast => CooldownScope::Fast,
        Scope::FastCredits => CooldownScope::FastCredits,
        Scope::Model => CooldownScope::Model(canonical_model.to_string()),
    }
}

pub(super) fn cooldown_set(
    cooldown: Option<&Cooldown>,
    canonical_model: &str,
) -> Option<CooldownSet> {
    cooldown.map(|c| CooldownSet {
        scope: cooldown_scope(c.scope, canonical_model).to_string(),
        until: c.until,
        reason: c.reason.to_string(),
        window: c.window.clone(),
    })
}

impl Relay {
    /// A head that answers none of the three header families (the api_key buckets, the fast lane's buckets, the
    /// unified windows) carries no sample and changes nothing.
    pub(super) async fn report_head_sample(
        &self,
        account: &AccountRow,
        head: &ResponseHead,
        reading: &HeadReading,
        canonical_model: &str,
        observed_at: i64,
        request_id: &str,
    ) {
        let Some(sample) = head_sample(head, reading, account.kind, canonical_model, observed_at)
        else {
            return;
        };
        self.router
            .report(Report::Sample {
                account_id: account.id.clone(),
                sample,
                incarnation: account.incarnation,
                source_request_id: Some(request_id.to_string()),
            })
            .await;
    }

    /// Hands the routing task the organization that the head names for the leg's account. The common answer names the
    /// one that the snapshot holds already, so the compare ahead of the send keeps it to one read and no mailbox slot.
    pub(super) async fn report_organization(&self, account: &AccountRow, head: &ResponseHead) {
        // The upstream spells the id as a lowercase UUID, as a stored identity does, so the compare with a stored id
        // is exact.
        let Some(organization) = head
            .get("anthropic-organization-id")
            .filter(|value| crate::facts::is_lowercase_uuid(value))
        else {
            return;
        };
        if self.router.snapshot().organization(&account.id) == Some(organization) {
            return;
        }
        self.router
            .report(Report::Organization {
                account_id: account.id.clone(),
                incarnation: account.incarnation,
                organization: organization.to_string(),
            })
            .await;
    }

    /// Only an OAuth head with the unified headers is evidence, and everything else changes nothing. A usage-based
    /// seat's overage family is its spend window against the monthly cap, so its head reports the share and the reset
    /// and never overage evidence.
    pub(super) async fn report_overage(
        &self,
        account: &AccountRow,
        unified: Option<&UnifiedHeaders>,
        observed_at: i64,
    ) {
        if account.kind != AccountKind::Oauth {
            return;
        }
        let Some(unified) = unified else {
            return;
        };
        if self.router.snapshot().usage_based(&account.id) {
            let utilization = unified.overage_utilization;
            if utilization.is_some() || unified.overage_reset.is_some() {
                self.router
                    .report(Report::SpendHead {
                        account_id: account.id.clone(),
                        utilization,
                        reset: unified.overage_reset,
                        observed_at,
                        incarnation: account.incarnation,
                    })
                    .await;
            }
            return;
        }
        let in_use = match unified.overage_in_use {
            Some(flag) => flag,
            None if unified.present() => false,
            None => return,
        };
        // The provider's overage reset when it sends one, else the latest reset among the shared windows that
        // read full.
        let reset = unified.overage_reset.or_else(|| {
            latest_full_reset([
                (unified.five_hour.utilization, unified.five_hour.reset),
                (unified.seven_day.utilization, unified.seven_day.reset),
            ])
        });
        self.router
            .report(Report::Overage {
                account_id: account.id.clone(),
                evidence: OverageEvidence {
                    in_use,
                    since: in_use.then_some(observed_at),
                    reset,
                    observed_at,
                    source: EvidenceSource::Head,
                    incarnation: account.incarnation,
                },
                incarnation: account.incarnation,
            })
            .await;
    }
}

/// The state a verdict marks its account with, who moved it as its mark site names it, and the upstream error's
/// message where the verdict read one.
pub(crate) type Mark = (AccountState, StateCause, Option<String>);

/// What a failover verdict tells the router, in order: the cooldown, or without one the end of the pin, then the
/// mark. `generations` is the attempt's `Generations`, whose members `incarnation`, `lifecycle` and `credential`
/// fence the mark: a verdict about a credential that was replaced, or a holder the id lost, while the request was in
/// flight lands nowhere. `refused_share` is the spend share that the refused head named, which the cooldown of a
/// usage-based seat refused at its cap keeps. Between legs no client byte has gone out yet, so the response half awaits
/// each report where it stands.
#[allow(clippy::too_many_arguments)]
pub(crate) fn failover_reports(
    account_id: &str,
    canonical_model: &str,
    cooldown: Option<Cooldown>,
    refused_share: Option<f64>,
    mark: Option<Mark>,
    pin: Option<PinRef>,
    request_id: &str,
    generations: Generations,
    set_at: i64,
) -> Vec<Report> {
    let mut reports = Vec::new();
    if let Some(cooldown) = cooldown {
        let row = CooldownRow {
            account_id: account_id.to_string(),
            scope: cooldown_scope(cooldown.scope, canonical_model),
            until: cooldown.until,
            set_at,
            reason: cooldown.reason.to_string(),
            window: cooldown.window,
            source_request_id: Some(request_id.to_string()),
            incarnation: generations.incarnation,
            spend_share: None,
        };
        reports.push(Report::Cooldown {
            account_id: account_id.to_string(),
            row,
            refused_share,
            pin,
            generations,
        });
    } else if let Some(pin) = pin {
        // A mark without a cooldown still ends the pin: the account cannot serve until an operator acts.
        reports.push(Report::PinInvalidated {
            account_id: account_id.to_string(),
            pin,
            mark: mark.as_ref().map(|(state, cause, _)| (*state, *cause)),
            generations,
        });
    }
    if let Some((state, cause, detail)) = mark {
        reports.push(Report::AccountState {
            account_id: account_id.to_string(),
            state,
            generations,
            cause,
            detail,
            dispatched_ordinal: None,
        });
    }
    reports
}
