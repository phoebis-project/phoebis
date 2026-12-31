//! The keepalive's rows in the ledger: what a probe cost, which request a probe kept warm, what a stopped recipe
//! wasted and which due probe went unsent, as the rollup rows carry them, and a probe answer's tokens by type.

use std::collections::BTreeMap;

use phoebis_bus::{user_agent_of, RequestObserved};
use phoebis_ledger::{KeepaliveDelta, Record, Speed, UNATTRIBUTED};
use phoebis_routing::PinUsage;
use phoebis_store::AccountKind;
use serde::{Deserialize, Serialize};

use crate::engine::Engine;
use crate::sessions::state::SessionKey;
use crate::warming::causes::SettlementOutcome;
use crate::warming::config::ONE_HOUR_MS;
use crate::warming::observation::{BookedCredit, RowAfterSave, Settlement, Skipped};
use crate::warming::usage::ProbeUsage;

/// The serving attempt's funding as the credit and the probe price it: one `Copy` value the saved forms convert at
/// `of` and `restore`, each saved form keeping its own members. The default is an attempt no account served yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AttemptFunding {
    /// The kind of the account the attempt was served on, `None` before any selection, which prices nothing.
    pub kind: Option<AccountKind>,
    /// Whether that account is a usage-based seat.
    pub usage_based: bool,
    /// Whether the attempt's answer reported overage in use.
    pub in_overage: bool,
}

/// The client label, the user agent, the request class and the effort a keepalive row keys, as the relay observed them
/// on the request the row describes. A saved charge flattens it, and a payload written ahead of a member reads it as
/// `None`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct RowClient {
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub request_class: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

impl RowClient {
    /// The four keys of the request `observed` describes.
    pub(crate) fn of(observed: &RequestObserved) -> RowClient {
        RowClient {
            client: Some(observed.client.class.clone()),
            user_agent: user_agent_of(&observed.headers),
            request_class: observed.client.request_class.clone(),
            effort: observed.shape.effort.clone(),
        }
    }
}

/// A probe answer's tokens by type. An answer that reports the aggregate `cache_creation_input_tokens` and no TTL
/// breakdown is priced as five-minute writes, which is how the relay's own usage parser reads the same answer. The
/// wasted counts would otherwise miss a charge the request ledger recognizes.
pub(crate) fn typed(usage: ProbeUsage) -> PinUsage {
    let (write_5m, write_1h) = match (usage.five_minutes, usage.one_hour) {
        (0, 0) => (usage.write, 0),
        split => split,
    };
    PinUsage {
        input: usage.input,
        cache_read: usage.read,
        write_5m,
        write_1h,
        output: usage.output,
    }
}

/// One delta of a recipe's key. An account the recipe never reached takes the ledger's reserved id, the one every
/// reader groups an unattributed row under, since an empty string would read as an account of its own. A client the
/// carrier holds none of takes the reserved id too, as an agent restored from a save that predates its label does
/// until its next request. A `fast` delta files under speed `fast`: a credit or a skip at its recipe's speed, beside
/// the fast requests the recipe keeps warm, and a settlement at its probe's answer's, beside the probe's own request
/// row.
#[allow(clippy::too_many_arguments)]
fn delta(
    at: i64,
    key: &SessionKey,
    key_generation: i64,
    pool_id: &str,
    account: Option<&str>,
    canonical_model: &str,
    kind: &str,
    client: &RowClient,
    fast: bool,
    funding: AttemptFunding,
) -> KeepaliveDelta {
    KeepaliveDelta {
        at,
        key_id: key.0.clone(),
        key_generation,
        pool_id: pool_id.to_string(),
        account_id: account
            .filter(|a| !a.is_empty())
            .unwrap_or(UNATTRIBUTED)
            .to_string(),
        canonical_model: canonical_model.to_string(),
        kind: kind.to_string(),
        client: client.client.as_deref().unwrap_or(UNATTRIBUTED).to_string(),
        user_agent: client.user_agent.clone(),
        request_class: client.request_class.clone(),
        effort: client.effort.clone(),
        speed: if fast { Speed::Fast } else { Speed::Standard },
        account_kind: funding.kind,
        usage_based: funding.usage_based,
        overage_in_use: funding.in_overage,
        ..Default::default()
    }
}

impl Engine {
    /// One request the previous recipe kept warm, its keys read off the agent under the lock into `credit`, so nothing
    /// here needs the lock back. `tier` and `band` are its request row's, so the credit prices at the cells and the
    /// windows that row does.
    pub(crate) fn record_kept_warm(&self, booked: BookedCredit) {
        let BookedCredit {
            credit,
            request_id,
            tier,
            band,
        } = booked;
        let mut d = delta(
            credit.at,
            &credit.key,
            credit.key_generation,
            &credit.pool_id,
            credit.account.as_deref(),
            &credit.model,
            "inference",
            &credit.client,
            credit.fast,
            credit.funding,
        );
        d.kept_warm_request_id = Some(request_id.to_string());
        d.kept_warm_requests = 1;
        if credit.ttl_ms == ONE_HOUR_MS {
            d.kept_warm_1h_tokens = credit.read;
        } else {
            d.kept_warm_5m_tokens = credit.read;
        }
        d.tier = tier;
        d.band = band;
        self.parts.ledger.record(Record::Keepalive(d));
    }

    /// One settled probe, wasted or an early return, filed under the funding its own cost row took: the kind and the
    /// class it was served under and its answer's overage and speed. The row keys the probe's own exchange (its
    /// instant, its band and the account tier it ran under) rather than the settlement's clock, so a settlement filed
    /// hours or a day later prices its counts at the cells and the revision the probe ran at.
    pub(crate) fn record_settlement(&self, settlement: Settlement) {
        let charge = settlement.charge;
        let mut d = delta(
            charge.at,
            &settlement.key,
            settlement.key_generation,
            &settlement.pool_id,
            charge.account.as_deref(),
            &settlement.canonical_model,
            "probe",
            &charge.client,
            // The speed the probe's answer reported, so the waste prices at the cells and files under the funding its
            // own cost row took even when a fast recipe's answer came back at standard speed.
            charge.usage.speed == Speed::Fast,
            charge.funding,
        );
        match settlement.outcome {
            SettlementOutcome::Wasted(label) => {
                let counts = typed(charge.usage);
                d.wasted_probes = 1;
                d.wasted_input_tokens = counts.input;
                d.wasted_cache_read_tokens = counts.cache_read;
                d.wasted_cache_write_5m_tokens = counts.write_5m;
                d.wasted_cache_write_1h_tokens = counts.write_1h;
                d.wasted_output_tokens = counts.output;
                d.wasted_probe_reasons = BTreeMap::from([(label.as_str().to_string(), 1)]);
            }
            SettlementOutcome::EarlyReturn => d.early_return_probes = 1,
        }
        d.tier = charge.tier;
        d.band = charge.band;
        self.parts.ledger.record(Record::Keepalive(d));
    }

    pub(crate) fn record_skipped(&self, skip: &Skipped) {
        let mut d = delta(
            skip.at,
            &skip.key,
            skip.key_generation,
            &skip.pool_id,
            skip.account.as_deref(),
            &skip.canonical_model,
            "probe",
            &skip.client,
            skip.fast,
            skip.funding,
        );
        d.probes_skipped = 1;
        self.parts.ledger.record(Record::Keepalive(d));
        self.parts
            .metrics
            .observe_skipped(&skip.pool_id, skip.state.as_str());
    }

    /// Sends the rows that wait for the ledger, in the order of their push. Each producer calls it behind its own push
    /// once the lock is released: a probe's landing, a landed save and the tick's lapse.
    pub(crate) fn flush(&self) {
        let rows = std::mem::take(&mut self.lock().warming.ledger_rows);
        for row in rows {
            match row {
                RowAfterSave::Settlement(settlement) => self.record_settlement(settlement),
                RowAfterSave::Skipped(skip) => self.record_skipped(&skip),
                RowAfterSave::Credit(booked) => self.record_kept_warm(booked),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The relay's own usage parser reads an aggregate `cache_creation_input_tokens` as five-minute writes,
    /// so a probe answer that carries only the aggregate costs what the same answer with the split costs.
    #[test]
    fn an_aggregate_only_cache_write_costs_a_five_minute_write() {
        let split = ProbeUsage {
            write: 2_000,
            five_minutes: 2_000,
            ..ProbeUsage::default()
        };
        let aggregate = ProbeUsage {
            write: 2_000,
            ..ProbeUsage::default()
        };
        assert_eq!(typed(aggregate), typed(split));
    }

    #[test]
    fn a_delta_without_an_account_takes_the_ledgers_reserved_id() {
        let key = ("desktop".to_string(), "session".to_string());
        let of = |account| {
            delta(
                0,
                &key,
                0,
                "main",
                account,
                "claude-sonnet-5",
                "probe",
                &RowClient::default(),
                false,
                AttemptFunding::default(),
            )
            .account_id
        };
        assert_eq!(of(None), UNATTRIBUTED, "a recipe with no account");
        assert_eq!(of(Some("")), UNATTRIBUTED, "a probe record that named none");
        assert_eq!(of(Some("a")), "a");
    }
}
