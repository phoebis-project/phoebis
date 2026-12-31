//! The break-even: the pause length at which a recipe's chain of probes costs one re-write of its prefix, the
//! default every ceiling of the policy resolves to and the cap its parked and horizon numbers stay under.

use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};

use phoebis_ledger::{
    funding_of, PlanTables, PriceRevisions, PriceTable, Speed, SubscriptionCosts, TypeMultiplier,
};
use phoebis_relay::{CacheTtlPolicy, TtlBranch};
use phoebis_routing::rules::{allows, process, RulesMode};
use phoebis_routing::{seconds_ms, RateTable, Rates};
use phoebis_store::{canonical_id, AccountKind, ModelRule};

use crate::warming::causes::Reason;
use crate::warming::config::{KeepalivePolicy, KeepaliveTiming, FIVE_MINUTES_MS, ONE_HOUR_MS};

/// How the attempt that served a probe was paid for, the ledger's own reading of an attempt's funding, so the
/// break-even factors and the rows a probe files under follow one rule. The keepalive reads it at standard speed, since
/// a fast recipe reads the fast cells whatever funds it.
pub use phoebis_ledger::Funding;

/// The fundings a pool's members bring to its ceilings, from each member's kind and usage-based class with no
/// overage, each once in the members' order: an OAuth member brings the plan's factors, an API-key member the dollar
/// rows, and a usage-based seat the dollar rows too.
pub fn pool_fundings(members: impl IntoIterator<Item = (AccountKind, bool)>) -> Vec<Funding> {
    let mut fundings: Vec<Funding> = Vec::new();
    for (kind, usage_based) in members {
        let funding = funding_of(Some(kind), usage_based, Some(false), Speed::Standard);
        if !fundings.contains(&funding) {
            fundings.push(funding);
        }
    }
    fundings
}

/// The read and write factors of one model under one funding, any unit: only their ratio enters the break-even.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BreakEvenFactors {
    pub read: f64,
    pub write_5m: f64,
    pub write_1h: f64,
}

impl BreakEvenFactors {
    fn write(&self, ttl_ms: i64) -> f64 {
        if ttl_ms > FIVE_MINUTES_MS {
            self.write_1h
        } else {
            self.write_5m
        }
    }

    /// A row's three cells, when the row prices all three.
    fn of(rates: &Rates) -> Option<BreakEvenFactors> {
        Some(BreakEvenFactors {
            read: rates.cache_read?,
            write_5m: rates.write_5m?,
            write_1h: rates.write_1h?,
        })
    }

    /// The cost model's three cache multipliers.
    fn of_multipliers(multipliers: &TypeMultiplier) -> BreakEvenFactors {
        BreakEvenFactors {
            read: multipliers.cache_read,
            write_5m: multipliers.cache_write_5m,
            write_1h: multipliers.cache_write_1h,
        }
    }
}

/// `(write - read) / (cadence * read)` in milliseconds for the entry's TTL, `None` when read is 0. Computed as
/// `floor((write - read) * (ttl_ms - lead_ms) / read)`: one probe interval is `ttl_ms - lead_ms`, so the cadence never
/// enters as a rounded figure, and the floor keeps the ceiling at or below the exact value within the nanosecond of
/// float slack below.
pub fn break_even_ms(
    factors: BreakEvenFactors,
    ttl_ms: i64,
    timing: &KeepaliveTiming,
) -> Option<i64> {
    let interval_ms = ttl_ms - timing.lead_ms(ttl_ms);
    if factors.read <= 0.0 || interval_ms <= 0 {
        return None;
    }
    let exact = (factors.write(ttl_ms) - factors.read) * interval_ms as f64 / factors.read;
    // The factors come from decimal tables a binary float holds only approximately, so a whole figure can land a
    // few ulps under its integer. A nanosecond of slack keeps the floor from dropping a millisecond to that noise.
    Some((exact + 1e-6).floor().max(0.0) as i64)
}

/// What every pool's ceilings read beside the pool's own policies, rules and fundings: the price rows in force at one
/// instant, the dated id the router's catalog names for each undated dollar row and the engine's timing. A pool list
/// builds them once, so every pool of one answer is priced at one instant on one `canonicals` answer.
pub struct CeilingInputs {
    pub(crate) rows: FactorRows,
    pub(crate) dated: HashMap<String, String>,
    pub(crate) timing: KeepaliveTiming,
}

/// The dollar rows of one speed, as the price table lists them.
struct SpeedRows {
    table: RateTable,
    tightest: BreakEvenFactors,
    /// The shipped revision's tightest rows at the rows' instant, built on the first recipe that falls back.
    shipped: OnceLock<BreakEvenFactors>,
}

impl SpeedRows {
    fn of(table: RateTable) -> SpeedRows {
        SpeedRows {
            tightest: tightest(table.rows.values().filter_map(BreakEvenFactors::of)),
            table,
            shipped: OnceLock::new(),
        }
    }
}

/// The rows that `factors` reads, built once so a tick that resolves every retained recipe builds each table's rows
/// and the tightest rows once rather than per recipe.
pub(crate) struct FactorRows {
    standard: SpeedRows,
    fast: SpeedRows,
    /// The cost model in force, whose type multipliers the plan's factors read. Held whole rather than borrowed, since
    /// a pool list's inputs outlive the read of the tables.
    costs: SubscriptionCosts,
    /// The instant the rows were built at, whose shipped revision the fallback reads.
    at: i64,
}

impl FactorRows {
    pub(crate) fn of(pricing: &PriceTable, tables: &PlanTables, at: i64) -> FactorRows {
        FactorRows {
            standard: SpeedRows::of(pricing.rate_table()),
            fast: SpeedRows::of(pricing.fast_rate_table()),
            costs: tables.revisions.in_force(at).clone(),
            at,
        }
    }

    fn at_speed(&self, fast: bool) -> &SpeedRows {
        if fast {
            &self.fast
        } else {
            &self.standard
        }
    }

    /// The factors for `canonical_model` under `funding`, at the fast cells when `fast`, on the cost model in force at
    /// the rows' instant. Plan funding reads the model's type multipliers, its own override over the shared ones type
    /// by type: a token costs the model's weight times the type's multiplier over the window's capacity, so the weight
    /// and a regime's capacity cancel from read over write, and a model without a weight breaks even where a weighted
    /// one does. Dollars read the standard rows, or the fast ones for a fast recipe, whose probes draw usage credits at
    /// the fast cells whatever funds the account, at a row's long-context rates when `prompt_tokens` is above their
    /// threshold, the set a probe's cost reads on the same prompt, and a model the price table prices nowhere takes the
    /// tightest row of that table (the smallest break-even among the priced rows). Probe costs do not read these
    /// factors.
    pub(crate) fn factors(
        &self,
        funding: Funding,
        canonical_model: &str,
        fast: bool,
        prompt_tokens: u64,
    ) -> BreakEvenFactors {
        if !fast && funding == Funding::Plan {
            return BreakEvenFactors::of_multipliers(&self.costs.multipliers(canonical_model));
        }
        self.at_speed(fast)
            .table
            .listed_rates(canonical_model, prompt_tokens)
            .and_then(|rates| BreakEvenFactors::of(&rates))
            .unwrap_or_else(|| self.priced_nowhere(funding, fast))
    }

    /// The models the dollar table prices, by their row keys.
    pub(crate) fn dollar_models(&self) -> impl Iterator<Item = &str> {
        self.standard.table.rows.keys().map(String::as_str)
    }

    /// A model no row and no override names: the tightest fast row for a fast recipe whatever funds it, and otherwise
    /// the plan's shared multipliers or the tightest dollar row.
    pub(crate) fn priced_nowhere(&self, funding: Funding, fast: bool) -> BreakEvenFactors {
        if !fast && funding == Funding::Plan {
            BreakEvenFactors::of_multipliers(&self.costs.type_multiplier)
        } else {
            self.at_speed(fast).tightest
        }
    }

    /// The shipped tightest row at the recipe's speed, in force at the rows' instant.
    fn shipped(&self, fast: bool) -> BreakEvenFactors {
        *self
            .at_speed(fast)
            .shipped
            .get_or_init(|| shipped_tightest(fast, self.at))
    }
}

/// The shipped price list, parsed once: the fallback below runs on every tick whose tables give no break-even. The
/// list is held rather than the factors, since it never changes and each call still reads the revision in force at
/// its own instant, where factors held from the first call would keep that call's revision past the date the next one
/// takes over.
static SHIPPED_PRICES: LazyLock<PriceRevisions> = LazyLock::new(PriceRevisions::shipped);

fn shipped_in_force(now: i64) -> &'static PriceTable {
    SHIPPED_PRICES.in_force(now)
}

/// The tightest row at the recipe's speed of the shipped price revision in force at `now`: what a recipe's ceilings
/// fall back to when the tables in force give no break-even, since an operator's price file with no usable row must
/// not leave a parked session probed until the session expires.
pub(crate) fn shipped_tightest(fast: bool, now: i64) -> BreakEvenFactors {
    let table = shipped_in_force(now);
    let rows = if fast {
        table.fast_rate_table()
    } else {
        table.rate_table()
    }
    .rows;
    tightest(rows.values().filter_map(BreakEvenFactors::of))
}

/// The smallest break-even any row gives at each TTL, as one set of factors in the ratio's own unit: a row
/// tightest on five minutes need not be tightest on an hour, and an unpriced model's ceiling stays under both.
/// No priced row at all gives a zero read, whose break-even is `None`.
fn tightest(rows: impl Iterator<Item = BreakEvenFactors>) -> BreakEvenFactors {
    let excess = |write: f64, read: f64| (write - read) / read;
    rows.filter(|row| row.read > 0.0)
        .map(|row| {
            (
                excess(row.write_5m, row.read),
                excess(row.write_1h, row.read),
            )
        })
        .reduce(|(a5, a1), (b5, b1)| (a5.min(b5), a1.min(b1)))
        .map_or(
            BreakEvenFactors {
                read: 0.0,
                write_5m: 0.0,
                write_1h: 0.0,
            },
            |(over_5m, over_1h)| BreakEvenFactors {
                read: 1.0,
                write_5m: 1.0 + over_5m,
                write_1h: 1.0 + over_1h,
            },
        )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ceilings {
    pub idle_ms: i64,
    pub parked_ms: i64,
    pub horizon_ms: i64,
    pub break_even_ms: i64,
    pub idle_share: f64,
}

impl Ceilings {
    /// The length of the ceiling that `reason` names and whether it is the break-even, `None` for another reason.
    /// `resolve` gives the idle ceiling the break-even where `max_idle_seconds` is 0 and caps the other two at it.
    pub(crate) fn limit_of(&self, reason: Reason) -> Option<(i64, bool)> {
        let limit = match reason {
            Reason::Horizon => self.horizon_ms,
            Reason::IdleLimit => self.idle_ms,
            Reason::ParkedLimit => self.parked_ms,
            _ => return None,
        };
        Some((limit, limit == self.break_even_ms))
    }
}

/// `max_idle_seconds` taken as set, above the break-even too, and the parked and horizon fields capped at the
/// break-even, a null field and `max_idle_seconds` 0 resolving to it. `idle_share` is the idle window's cost as a share
/// of one re-write, `cadence * idle_hours * read / write`, which a window set far enough past the break-even reads
/// above one.
pub fn resolve(
    policy: &KeepalivePolicy,
    factors: BreakEvenFactors,
    ttl_ms: i64,
    timing: &KeepaliveTiming,
) -> Option<Ceilings> {
    let break_even = break_even_ms(factors, ttl_ms, timing)?;
    let capped =
        |seconds: Option<u64>| seconds.map_or(break_even, |s| seconds_ms(s).min(break_even));
    let idle_ms = match policy.max_idle_seconds {
        0 => break_even,
        seconds => seconds_ms(seconds),
    };
    let idle_share =
        timing.cadence_per_hour(ttl_ms) * (idle_ms as f64 / ONE_HOUR_MS as f64) * factors.read
            / factors.write(ttl_ms);
    Some(Ceilings {
        idle_ms,
        parked_ms: capped(policy.max_parked_seconds),
        horizon_ms: capped(policy.scheduled_horizon_seconds),
        break_even_ms: break_even,
        idle_share,
    })
}

/// `resolve` on `factors`, or on the shipped price table's tightest row at the recipe's speed where the tables in force
/// give no break-even (no priced row, or a free read), so a ceiling is never unbounded. The shipped row is the one in
/// force at the instant `rows` were built at.
pub(crate) fn resolve_or_shipped(
    policy: &KeepalivePolicy,
    factors: BreakEvenFactors,
    ttl_ms: i64,
    timing: &KeepaliveTiming,
    fast: bool,
    rows: &FactorRows,
) -> Option<Ceilings> {
    resolve(policy, factors, ttl_ms, timing)
        .or_else(|| resolve(policy, rows.shipped(fast), ttl_ms, timing))
}

/// The lowest and the highest figure a pool's combinations resolve to, equal when every combination agrees.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct Range {
    pub min: f64,
    pub max: f64,
}

impl Range {
    fn widen(range: Option<Range>, value: f64) -> Range {
        range.map_or(
            Range {
                min: value,
                max: value,
            },
            |r| Range {
                min: r.min.min(value),
                max: r.max.max(value),
            },
        )
    }
}

/// A pool's ceilings in seconds and its idle window's share of one re-write, each as the range its members'
/// fundings, the main agent's TTLs and the pool's models span. The console shows them beside the policy's fields,
/// since it holds no price of its own.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ResolvedCeilings {
    pub break_even_seconds: Range,
    pub horizon_seconds: Range,
    pub idle_seconds: Range,
    pub idle_share: Range,
    pub parked_seconds: Range,
}

impl CeilingInputs {
    /// `resolve` over every combination of `fundings` (`pool_fundings`), the main agent's TTL for each under
    /// `cache_ttl` (both TTLs when the policy leaves the markers as sent) and the models `model_rules` allow, each at
    /// standard speed and on a prompt under any long-context threshold, the one the dialog's figures describe. The
    /// models are the dollar table's rows and the ids the TTL sets and the rules' wildcard-free entries name, and each
    /// is folded, judged, priced and given its TTL as a request on it would be. A row keyed undated that `dated` maps
    /// to the catalog's dated id is judged under that id, which is what a request on it runs under, so a deny entry
    /// naming the dated id drops the row. Rules that allow none of them leave a model priced nowhere. Tables that give
    /// no break-even fall back to the shipped tightest row (`resolve_or_shipped`). `None` with no funding, which a
    /// pool with no member brings.
    pub fn resolve_pool(
        &self,
        keepalive: &KeepalivePolicy,
        cache_ttl: &CacheTtlPolicy,
        model_rules: &[ModelRule],
        fundings: &[Funding],
    ) -> Option<ResolvedCeilings> {
        let processed = process(&[], RulesMode::Extend, model_rules);
        let named = cache_ttl
            .plan
            .models
            .iter()
            .chain(&cache_ttl.metered.models)
            .map(|m| m.model.as_str())
            .chain(
                model_rules
                    .iter()
                    .map(|r| r.pattern.as_str())
                    .filter(|p| !p.contains(['*', '?', '\\'])),
            )
            // A request's model reaches the rows lowercased and without its `[1m]` suffix, so a name spelled otherwise
            // would miss every row and add a combination no request runs.
            .map(canonical_id);
        let mut models: Vec<String> = self
            .rows
            .dollar_models()
            .map(str::to_string)
            .chain(named)
            .filter(|model| allows(&processed, self.dated.get(model).unwrap_or(model)))
            .collect();
        models.sort_unstable();
        models.dedup();
        let mut resolved: Option<ResolvedCeilings> = None;
        for &funding in fundings {
            let metered = funding != Funding::Plan;
            let picks: Vec<(BreakEvenFactors, &str)> = if models.is_empty() {
                vec![(self.rows.priced_nowhere(funding, false), "")]
            } else {
                models
                    .iter()
                    .map(|model| (self.rows.factors(funding, model, false, 0), model.as_str()))
                    .collect()
            };
            for (factors, model) in picks {
                let ttls = match cache_ttl.ttl_for(model, TtlBranch::Main, metered) {
                    Some(ttl) => vec![ttl.ms()],
                    None => vec![FIVE_MINUTES_MS, ONE_HOUR_MS],
                };
                for ttl in ttls {
                    let Some(ceilings) = resolve_or_shipped(
                        keepalive,
                        factors,
                        ttl,
                        &self.timing,
                        false,
                        &self.rows,
                    ) else {
                        continue;
                    };
                    let seconds = |ms: i64| ms as f64 / 1_000.0;
                    let previous = resolved.as_ref();
                    resolved = Some(ResolvedCeilings {
                        break_even_seconds: Range::widen(
                            previous.map(|r| r.break_even_seconds),
                            seconds(ceilings.break_even_ms),
                        ),
                        horizon_seconds: Range::widen(
                            previous.map(|r| r.horizon_seconds),
                            seconds(ceilings.horizon_ms),
                        ),
                        idle_seconds: Range::widen(
                            previous.map(|r| r.idle_seconds),
                            seconds(ceilings.idle_ms),
                        ),
                        idle_share: Range::widen(
                            previous.map(|r| r.idle_share),
                            ceilings.idle_share,
                        ),
                        parked_seconds: Range::widen(
                            previous.map(|r| r.parked_seconds),
                            seconds(ceilings.parked_ms),
                        ),
                    });
                }
            }
        }
        resolved
    }
}

#[cfg(test)]
mod tests {
    use phoebis_ledger::{effective_instant, test_tables, CostRevisions};

    use super::*;

    /// Ahead of the first revision of each table, which is then the one in force.
    const NOW: i64 = 1_000_000;

    /// One weighted model and one model the plan leaves unweighted.
    const COSTS: &str = include_str!("../../tests/fixtures/break_even_costs.yaml");

    /// The tightest row is Sonnet's at both TTLs: its read is the largest share of its writes.
    const PRICES: &str = include_str!("../../tests/fixtures/break_even_prices.yaml");

    fn rows_of(prices: &str, costs: &str) -> FactorRows {
        FactorRows::of(
            PriceRevisions::from_yaml(prices, "test").unwrap().latest(),
            &test_tables::tables(CostRevisions::from_yaml(costs).unwrap()),
            NOW,
        )
    }

    /// The boundary is the shipped file's second date, read through the loader so the test pins no shipped date. The
    /// earlier instant is read first, as a tick before the date would, so a figure held from the first call reads one
    /// revision at both.
    #[test]
    fn two_calls_on_either_side_of_a_shipped_revisions_date_read_the_two_revisions() {
        let shipped = PriceRevisions::shipped();
        let boundary = shipped
            .iter()
            .nth(1)
            .and_then(|revision| effective_instant(&revision.effective))
            .expect("the shipped price file carries a second revision");
        let before = shipped_in_force(boundary - 1);
        let after = shipped_in_force(boundary);
        assert_eq!(
            before,
            shipped.in_force(boundary - 1),
            "the revision before the date"
        );
        assert_eq!(
            after,
            shipped.in_force(boundary),
            "the revision from the date on"
        );
        assert_ne!(
            before.effective, after.effective,
            "the two calls read two revisions"
        );
    }

    /// The class decides after the kind: a usage-based seat's probe settles in dollars whatever the overage flag, as an
    /// API-key member's does, and a plan account's in its window share or, in overage, in dollars.
    #[test]
    fn a_usage_based_seat_funds_its_probes_in_dollars_whatever_the_overage_flag() {
        for in_overage in [false, true] {
            assert_eq!(
                (
                    funding_of(
                        Some(AccountKind::Oauth),
                        true,
                        Some(in_overage),
                        Speed::Standard
                    ),
                    funding_of(
                        Some(AccountKind::ApiKey),
                        false,
                        Some(in_overage),
                        Speed::Standard
                    )
                ),
                (Funding::UsageBased, Funding::ApiKey),
                "overage flag {in_overage}"
            );
        }
        assert_eq!(
            (
                funding_of(
                    Some(AccountKind::Oauth),
                    false,
                    Some(false),
                    Speed::Standard
                ),
                funding_of(Some(AccountKind::Oauth), false, Some(true), Speed::Standard)
            ),
            (Funding::Plan, Funding::Overage)
        );
    }

    #[test]
    fn a_plan_recipe_reads_the_plans_multipliers_on_every_model_and_a_dollar_recipe_its_row_or_the_tightest_row(
    ) {
        let rows = rows_of(PRICES, COSTS);
        let timing = KeepaliveTiming::default();
        let both = |funding: Funding, model: &str| {
            let factors = rows.factors(funding, model, false, 0);
            (
                break_even_ms(factors, FIVE_MINUTES_MS, &timing),
                break_even_ms(factors, ONE_HOUR_MS, &timing),
            )
        };
        assert_eq!(
            both(Funding::Plan, "claude-opus-5-5"),
            (Some(11_760_000), Some(158_760_000)),
            "the plan's read of 0.025 against both writes of 1.25"
        );
        assert_eq!(
            both(Funding::Plan, "claude-opus-5-5-20261001"),
            both(Funding::Plan, "claude-opus-5-5"),
            "a dated id reads its undated row"
        );
        assert_eq!(
            rows.factors(Funding::ApiKey, "claude-opus-5-5", false, 0),
            BreakEvenFactors {
                read: 0.2 / 1_000_000.0,
                write_5m: 5.0 / 1_000_000.0,
                write_1h: 8.0 / 1_000_000.0,
            },
            "an api key reads the dollar row"
        );
        for funding in [Funding::ApiKey, Funding::Overage] {
            assert_eq!(
                both(funding, "claude-opus-5-5"),
                (Some(5_760_000), Some(126_360_000)),
                "{funding:?} reads the dollar row"
            );
        }
        assert_eq!(
            both(Funding::Plan, "claude-sonnet-5-5"),
            both(Funding::Plan, "claude-opus-5-5"),
            "a model the plan leaves unweighted breaks even on the plan's multipliers, since the weight cancels"
        );
        assert_eq!(
            both(Funding::Plan, "claude-unlisted-9"),
            both(Funding::Plan, "claude-opus-5-5"),
            "a plan recipe on a model neither table prices breaks even on the plan's multipliers too"
        );
        assert_eq!(
            both(Funding::ApiKey, "claude-unlisted-9"),
            (Some(2_760_000), Some(61_560_000)),
            "a dollar recipe on a model neither table prices takes the smallest break-even of the priced rows, Sonnet's"
        );
    }

    /// On the shipped tables `claude-opus-5` has a dollar row and a plan weight other than Opus 5.5's. A token costs
    /// the model's weight times the type's multiplier, so the weight cancels from read over write and a plan recipe on
    /// it breaks even where every plan recipe does.
    #[test]
    fn a_plan_recipe_breaks_even_on_the_plans_multipliers_whatever_the_models_weight() {
        let timing = KeepaliveTiming::default();
        let both = |rows: &FactorRows, model: &str| {
            let factors = rows.factors(Funding::Plan, model, false, 0);
            (
                break_even_ms(factors, FIVE_MINUTES_MS, &timing),
                break_even_ms(factors, ONE_HOUR_MS, &timing),
            )
        };
        let shipped = FactorRows::of(
            PriceRevisions::shipped().in_force(NOW),
            &PlanTables::shipped(),
            NOW,
        );
        assert_eq!(
            both(&shipped, "claude-opus-5"),
            (Some(11_760_000), Some(158_760_000)),
            "44.1 h on the hour, not the 17.1 h of its dollar row"
        );
        assert_eq!(
            both(&shipped, "claude-opus-5"),
            both(&shipped, "claude-opus-5-5"),
            "the same figure as Opus 5.5 at another weight"
        );
        let costs = COSTS.replace(
            "overrides: {}",
            "overrides:\n      claude-sonnet-5-5: {type_multiplier: {cache_read: 0.05}}",
        );
        assert_eq!(
            both(&rows_of(PRICES, &costs), "claude-sonnet-5-5"),
            (Some(5_760_000), Some(77_760_000)),
            "an unweighted model's own multipliers stand in for the shared ones: a read of 0.05 against 1.25"
        );
    }

    /// The tightest row differs by TTL: `claude-early-1` gains the least over its read on a five-minute write and
    /// `claude-late-1` on a one-hour write, so a model priced nowhere takes each TTL's smallest excess rather than one
    /// whole row.
    const SPLIT_PRICES: &str = r#"
revisions:
  - effective: 2026-01-01
    models:
      claude-early-1: {input: 1, cache_write_5m: 2, cache_write_1h: 10, cache_read: 1, output: 1}
      claude-late-1: {input: 1, cache_write_5m: 5, cache_write_1h: 3, cache_read: 1, output: 1}
"#;

    #[test]
    fn a_model_priced_nowhere_takes_the_tightest_row_of_each_ttl() {
        let rows = rows_of(SPLIT_PRICES, COSTS);
        let timing = KeepaliveTiming::default();
        let at = |model: &str, ttl_ms: i64| {
            break_even_ms(
                rows.factors(Funding::ApiKey, model, false, 0),
                ttl_ms,
                &timing,
            )
        };
        assert_eq!(
            (
                at("claude-early-1", FIVE_MINUTES_MS),
                at("claude-late-1", ONE_HOUR_MS)
            ),
            (Some(240_000), Some(6_480_000)),
            "each row's own figure at the TTL it is tightest on"
        );
        assert_eq!(
            (
                at("claude-unlisted-9", FIVE_MINUTES_MS),
                at("claude-unlisted-9", ONE_HOUR_MS)
            ),
            (Some(240_000), Some(6_480_000)),
            "the early row on five minutes and the late row on an hour"
        );
    }

    /// Fast cells that are no multiple of the standard ones, and a second model with no fast cells of its own.
    const FAST_PRICES: &str = r#"
revisions:
  - effective: 2026-01-01
    models:
      claude-opus-5-5:
        input: 4
        cache_write_5m: 1.25
        cache_write_1h: 2.0
        cache_read: 0.1
        output: 20
        fast: {input: 8, cache_write_5m: 2.5, cache_write_1h: 4.0, cache_read: 0.4, output: 40}
      claude-sonnet-5-5: {input: 2, cache_write_5m: 2.5, cache_write_1h: 4, cache_read: 0.2, output: 10}
"#;

    #[test]
    fn a_fast_recipe_reads_the_fast_cells_and_a_model_without_them_its_standard_ones() {
        let rows = rows_of(FAST_PRICES, COSTS);
        let timing = KeepaliveTiming::default();
        let at = |model: &str, fast: bool| {
            break_even_ms(
                rows.factors(Funding::ApiKey, model, fast, 0),
                FIVE_MINUTES_MS,
                &timing,
            )
        };
        assert_eq!(
            (at("claude-opus-5-5", false), at("claude-opus-5-5", true)),
            (Some(2_760_000), Some(1_260_000)),
            "46 minutes at the standard cells, 21 at the fast ones"
        );
        assert_eq!(
            at("claude-sonnet-5-5", true),
            at("claude-sonnet-5-5", false),
            "a model with no fast cells prices a fast recipe at its standard ones, as the price table lists it"
        );
        assert_eq!(
            (
                at("claude-unlisted-9", false),
                at("claude-unlisted-9", true)
            ),
            (Some(2_760_000), Some(1_260_000)),
            "a model priced nowhere takes the tightest row of the table its speed reads"
        );
    }

    /// One row priced by prompt length whose set over the threshold reads dearer against its writes: a read of 0.1
    /// against a 1.25 write up to 1,000 prompt tokens, and 0.5 against 2.5 over them.
    const LONG_CONTEXT_PRICES: &str = r#"
revisions:
  - effective: 2026-01-01
    models:
      claude-haiku-5-5:
        input: 1
        cache_write_5m: 1.25
        cache_write_1h: 2
        cache_read: 0.1
        output: 5
        long_context: {over: 1000, input: 2, cache_write_5m: 2.5, cache_write_1h: 4, cache_read: 0.5, output: 10}
"#;

    #[test]
    fn a_prompt_over_the_threshold_breaks_even_at_the_long_context_cells() {
        let rows = rows_of(LONG_CONTEXT_PRICES, COSTS);
        let timing = KeepaliveTiming::default();
        let at = |model: &str, fast: bool, prompt_tokens: u64| {
            break_even_ms(
                rows.factors(Funding::ApiKey, model, fast, prompt_tokens),
                FIVE_MINUTES_MS,
                &timing,
            )
        };
        assert_eq!(
            (
                at("claude-haiku-5-5", false, 0),
                at("claude-haiku-5-5", false, 1_000),
                at("claude-haiku-5-5", false, 1_001)
            ),
            (Some(2_760_000), Some(2_760_000), Some(960_000)),
            "46 minutes up to the threshold, 16 past it"
        );
        assert_eq!(
            at("claude-haiku-5-5-20261001", false, 1_001),
            Some(960_000),
            "a dated id reads its undated row's set"
        );
        assert_eq!(
            at("claude-haiku-5-5", true, 1_001),
            Some(960_000),
            "a model without fast cells prices a fast recipe at the set its prompt selects, as the price table does"
        );
    }
}
