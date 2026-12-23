//! The tick's reads of a retained recipe: the pool's policy, the ceilings and the gate against the router's state.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use phoebis_ledger::{funding_of, Speed};
use phoebis_routing::{seconds_ms, Holder, LineWindow, RegistrySnapshot};
use phoebis_store::{AccountState, CooldownScope, OveragePolicy, PinKey, PoolRow};

use crate::sessions::state::Agent;
use crate::warming::agent::AgentWarming;
use crate::warming::breakeven::{resolve_or_shipped, Ceilings, FactorRows, Funding};
use crate::warming::causes::{Reason, Wasted};
use crate::warming::config::{floor_ttl_ms, KeepalivePolicy};

/// What the ceilings decide for one retained recipe at a tick: probe on, hold the recipe under `horizon` while its wake
/// lies beyond the horizon, or end it under `idle_limit` or `parked_limit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    Probe,
    Horizon,
    IdleLimit,
    ParkedLimit,
}

pub(crate) struct RouterView {
    /// `(pool, account)` of every member whose spend rows refuse it now: the gate holds a probe pinned there.
    pub budgets: BTreeSet<(String, String)>,
    /// A retained model name to the one the router keys its rows on, for the names that differ.
    pub canonical: HashMap<String, String>,
    /// `(account, scope)` of every live cooldown row to its window, so the gate can tell a plan-window row apart.
    pub cooled: BTreeMap<(String, CooldownScope), String>,
    /// The accounts whose usage credits block the fast lane: the gate holds a fast probe pinned there. The same reading
    /// blocks the account's extra usage, so in a pool under `allow` a spent plan window holds a standard probe pinned
    /// there whatever `spent_moves` names.
    pub credits: BTreeSet<String>,
    /// Each window at which a line of a pool closes a member to a standard request, as the router's selection reads
    /// it. With the pool's spent rule on, the gate holds a standard probe pinned on such a member of the key's pool
    /// under `Reason::Spent`, the reason of a spent window, where the line binds the probe's model (a ceiling window
    /// that the model draws, or the Fable line for a model with no week of its own) and the window resets past the last
    /// instant up to which the agent is probed or names no reset: at a refusing line whatever `spent_moves` names, and
    /// at a steering line only while `spent_moves` names the pin.
    pub line_windows: Vec<LineWindow>,
    pub overage: BTreeSet<String>,
    /// The `PinKey` of each retained pin, under its canonical model, to the pinned account's id and the incarnation the
    /// pin was made on: the holder a probe would actually run on, so a sibling's pin never overwrites an agent's own.
    pub pins: HashMap<PinKey, Holder>,
    /// Each pool's keepalive policy, parsed once per tick rather than once per recipe.
    pub policies: HashMap<String, KeepalivePolicy>,
    pub snapshot: Arc<RegistrySnapshot>,
    /// The usage-based seats at their spend cap: the gate holds a probe pinned there.
    pub spent: BTreeSet<String>,
    /// The `PinKey` of each standard pin that the router's spent rule would move to a sibling, keyed like `pins`.
    pub spent_moves: HashSet<PinKey>,
    /// `(account, window, reset)` of each plan window that reads spent, as the router's spent rule reads it: the gate
    /// holds a standard probe that is pinned there and whose model draws the window, while the window resets past the
    /// last instant up to which the agent is probed or names no reset. In a pool under `allow` it holds such a probe
    /// only while `spent_moves` names its pin or `credits` names its account.
    pub spent_windows: Vec<(String, String, Option<i64>)>,
}

/// Every pool's keepalive policy in `snapshot`, by pool id.
pub(crate) fn pool_policies(snapshot: &RegistrySnapshot) -> HashMap<String, KeepalivePolicy> {
    snapshot
        .pools()
        .map(|pool| {
            (
                pool.id.clone(),
                KeepalivePolicy::from_json(&pool.keepalive_json),
            )
        })
        .collect()
}

/// What the gate decided for a due recipe: wait with a reason, or drop it with the label its probes settle under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Gate {
    Drop(Reason, Wasted),
    Hold(Reason),
}

/// The key's opt-out drops the recipe, a disabled pool holds it, and the pool's current id lands on the agent. Answers
/// the key's pool and its current policy, which the ceilings and the gate read, so a horizon raised in the console
/// reaches a held recipe at the next tick and an opt-out discards a held prompt rather than leaving it retained, and
/// whether the agent's pool moved.
pub(crate) fn refresh_policy<'v>(
    view: &'v RouterView,
    agent: &Agent,
    warming: &mut AgentWarming,
) -> Result<(&'v PoolRow, &'v KeepalivePolicy, bool), Gate> {
    // The operator's opt-out reaches an idle session here, not only at its next request: the recipe is dropped
    // rather than held, because nothing on that key may be probed again until its keepalive permission is back.
    let Some(key) = view
        .snapshot
        .key(&agent.key_id)
        .filter(|k| k.companion_permissions.keepalive)
    else {
        return Err(Gate::Drop(Reason::KeyOptedOut, Wasted::Released));
    };
    // The view's map is read in the same lookup, so a pool the map lacks holds as a disabled one does.
    let Some((pool, policy)) = view
        .snapshot
        .pool(&key.pool_id)
        .filter(|p| p.enabled)
        .zip(view.policies.get(&key.pool_id))
    else {
        return Err(Gate::Hold(Reason::PoolDisabled));
    };
    // The pool's policy may have changed since admission, and an admin may have moved the key to another pool
    // without a request following. The ceilings, the budget and the probe's own delta all read the pool the key
    // belongs to now.
    let moved = warming.pool_id != key.pool_id;
    if moved {
        warming.pool_id = key.pool_id.clone();
    }
    Ok((pool, policy, moved))
}

/// The ceilings of one agent at a tick: its policy, the factors of its model under its account's funding (dollars
/// at the fast cells for a fast recipe, dollars for an account the view lacks) from the tick's rows, its TTL and the
/// agent's timing. Tables that give no break-even (no priced row, or a free read) fall back to the shipped price
/// table's tightest row at the recipe's speed, so a ceiling is never unbounded. A timing whose lead is the whole TTL
/// leaves no probe interval, and nothing is probed.
pub(crate) fn ceilings_for(
    warming: &AgentWarming,
    policy: &KeepalivePolicy,
    view: &RouterView,
    rows: &FactorRows,
) -> Ceilings {
    let fast = warming.fast();
    let funding = warming
        .account_id()
        .and_then(|id| view.snapshot.account(id))
        .map_or(Funding::ApiKey, |account| {
            funding_of(
                Some(account.kind),
                view.snapshot.usage_based(&account.id),
                Some(view.overage.contains(&account.id)),
                Speed::Standard,
            )
        });
    resolve_or_shipped(
        policy,
        rows.factors(
            funding,
            &warming.canonical_model,
            fast,
            warming.current.as_ref().map_or(0, |o| o.expected),
        ),
        floor_ttl_ms(warming.ttl_ms),
        &warming.timing,
        fast,
        rows,
    )
    .unwrap_or(Ceilings {
        idle_ms: 0,
        parked_ms: 0,
        horizon_ms: 0,
        break_even_ms: 0,
        idle_share: 0.0,
    })
}

/// The spec's "Scheduling against router state" row, in its order, after `refresh_policy` answered `pool`. `Err`
/// names why the due probe waits. `Ok` lets the probe run on the holder it names, the recipe's holder: the account id
/// with the incarnation the recipe was last answered on. The pinned account's subscription term holds the probe under
/// `ineligible_credential` once it ended, and while the probe's due time plus its interval (the TTL less the lead)
/// passes the end, since the cache that probe writes dies at the end. The end is `term::end_of`'s, the one the router's
/// wind-down reads, so the last interval before a trial end still ahead holds too and probing resumes once the trial
/// end passes. `probes_until` is the last instant up to which the ceilings still say probe for the agent, `None` where
/// none stands, as `probes_until` of the probe module answers it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gate(
    view: &RouterView,
    agent: &Agent,
    warming: &AgentWarming,
    request_open: bool,
    session_id: &str,
    pool: &PoolRow,
    policy: &KeepalivePolicy,
    probes_until: Option<i64>,
    now: i64,
) -> Result<Holder, Reason> {
    // A probe keeps the session on the account it warmed only while the pin outlives the probe's due time:
    // the recipe's own TTL less the lead, so a five-minute recipe needs about four minutes of pin and a
    // one-hour one about fifty-four. The save-time floor of 300 s stays the one hard refusal.
    let due_after_ms = floor_ttl_ms(warming.ttl_ms) - warming.timing.lead_ms(warming.ttl_ms);
    if seconds_ms(pool.affinity_ttl_seconds) < due_after_ms {
        return Err(Reason::AffinityTooShort);
    }
    if !policy.enabled {
        return Err(Reason::KeepaliveOff);
    }
    // A recipe with no holder names no incarnation to tell a re-paired account from the one that answered it. While
    // the agent's own request is open, its selection is still out and the recipe waits for it. A restored record with
    // no open request waits for the agent's next request, which arms it.
    let Some(holder) = warming.holder.as_ref() else {
        return Err(if request_open {
            Reason::AwaitingSelection
        } else {
            Reason::PinMoved
        });
    };
    let pin_key = PinKey::new(
        &agent.key_id,
        session_id,
        &agent.id,
        &warming.canonical_model,
    );
    // The probe replays the prompt on the holder that last answered the recipe. A pin that names another holder has
    // moved since, and a probe there would write the whole prompt cold, so the recipe waits for the next request that
    // arms it on the pin's account.
    if view
        .pins
        .get(&pin_key)
        .is_some_and(|pinned| pinned != holder)
    {
        return Err(Reason::PinMoved);
    }
    let Some(account) = view
        .snapshot
        .account(&holder.account_id)
        .filter(|account| account.enabled)
    else {
        return Err(Reason::Paused);
    };
    if matches!(
        account.state,
        AccountState::ReauthRequired | AccountState::FundingRequired
    ) {
        return Err(Reason::Reauth);
    }
    // A hold rather than a pause, read live on every poll like the budget below: an operator who turns the cancel
    // off, or a profile read that clears the plan-ended flag, releases the probe on the next tick.
    if let Some(term) = view.snapshot.term(&account.id) {
        let last_interval = warming
            .due_at()
            .zip(phoebis_routing::term::end_of(term, now))
            .is_some_and(|(due, end)| due + due_after_ms > end);
        if last_interval || phoebis_routing::term::ended(term, now) {
            return Err(Reason::IneligibleCredential);
        }
    }
    let fast = warming.fast();
    // The router's own rule decides which live row holds the probe: a fast recipe passes a plan-window row on the
    // account and holds on its own lane's, as a fast request does.
    let cooled = view.cooled.iter().any(|((id, scope), window)| {
        id == &account.id
            && phoebis_routing::cooldown_holds(scope, window, &warming.canonical_model, fast)
    });
    if cooled {
        return Err(Reason::Cooled);
    }
    // A fast recipe draws usage credits, not a plan window, so plan overage does not hold it.
    if !fast && view.overage.contains(&account.id) && pool.overage_policy != OveragePolicy::Allow {
        return Err(Reason::Overage);
    }
    // Read live on every poll like the two holds above: the period's end or a raised budget clears it on the
    // next tick, and a real request that moves the pin clears it, since it arms the recipe on the pin's account.
    if view
        .budgets
        .contains(&(pool.id.clone(), account.id.clone()))
    {
        return Err(Reason::Budget);
    }
    // The selector's own two tests on the pin, read live like the holds above, so such a probe writes no rejected
    // request row at each rung of the ladder. The spend funds every lane, and the credits the fast one alone.
    if view.spent.contains(&account.id) {
        return Err(Reason::Spent);
    }
    if fast && view.credits.contains(&account.id) {
        return Err(Reason::Credits);
    }
    // A spent plan window whose reset lies past the last instant up to which the agent is probed: no probe before that
    // instant keeps a cache that a turn could read on this account. Under `allow` the account can serve the returning
    // turn in overage unless the spent rule moves the pin, so there the window holds a pin that `spent_moves` names or
    // one on an account whose extra usage reads as blocked. A window that names no reset holds under each ceiling, and
    // a dated one only where such an instant stands. Read live like the holds above, and the pin stays.
    let past_probes =
        |reset: &Option<i64>| reset.is_none_or(|reset| probes_until.is_some_and(|end| reset > end));
    let draws = |window: &str| {
        phoebis_routing::plan_windows(&warming.canonical_model).any(|name| name == window)
    };
    let spent_rule = !fast && pool.shedding.migrate_when_spent;
    let spent_past_probes = spent_rule
        && (pool.overage_policy != OveragePolicy::Allow
            || view.credits.contains(&account.id)
            || view.spent_moves.contains(&pin_key))
        && view
            .spent_windows
            .iter()
            .any(|(id, window, reset)| id == &account.id && draws(window) && past_probes(reset));
    // No overage policy lifts a line of the key's pool. A refusing line holds the probe as a spent window does under a
    // policy other than `allow`, since the returning turn leaves this account or is refused. At a steering line a
    // session that the spent rule cannot move is served on its account, so there the line holds a pin that
    // `spent_moves` names alone.
    let at_line_past_probes = spent_rule
        && view.line_windows.iter().any(|line| {
            line.pool_id == pool.id
                && line.account_id == account.id
                && line.line.binds(
                    &line.window,
                    phoebis_routing::window_for(&warming.canonical_model),
                )
                && (line.refuses || view.spent_moves.contains(&pin_key))
                && past_probes(&line.reset)
        });
    if spent_past_probes || at_line_past_probes {
        return Err(Reason::Spent);
    }
    Ok(holder.clone())
}

#[cfg(test)]
mod tests {
    use phoebis_ledger::PlanTables;
    use phoebis_routing::Line;
    use phoebis_store::AccountKind;

    use crate::sessions::state::{AgentState, HeldPark, Park, ParkKind};
    use crate::warming::config::KeepaliveTiming;
    use crate::warming::observation::Observation;
    use crate::warming::probe::{idle_ends_at, probes_until};
    use crate::warming::recipe::make_recipe;
    use crate::warming::savings::{AttemptFunding, RowClient};

    use super::*;

    /// One pool holding one key and two members, subscription account `o` and api_key account `a`, with keepalive
    /// on.
    fn pool_view(o_in_overage: bool) -> RouterView {
        pool_view_under(o_in_overage, OveragePolicy::Allow)
    }

    /// `pool_view` with the pool's overage policy named, for a case the overage hold has to reach.
    fn pool_view_under(o_in_overage: bool, overage_policy: OveragePolicy) -> RouterView {
        pool_view_with(o_in_overage, |pool| PoolRow {
            overage_policy,
            ..pool
        })
    }

    /// `pool_view` with the pool as `shape` rewrites it, for a case on a setting of the pool.
    fn pool_view_with(o_in_overage: bool, shape: impl FnOnce(PoolRow) -> PoolRow) -> RouterView {
        let policy = KeepalivePolicy {
            enabled: true,
            ..KeepalivePolicy::default()
        };
        let account = |id: &str, kind| phoebis_store::AccountRow::for_tests(id, kind);
        let member = |account_id: &str| phoebis_store::PoolMember {
            pool_id: "main".into(),
            account_id: account_id.into(),
            priority: 0,
            budget_daily_usd: None,
            budget_monthly_usd: None,
        };
        let load = phoebis_store::RegistryLoad {
            accounts: vec![
                account("a", AccountKind::ApiKey),
                account("o", AccountKind::Oauth),
            ],
            keys: vec![phoebis_store::ApiKeyRow {
                id: "k".into(),
                label: "k".into(),
                notes: None,
                pool_id: "main".into(),
                enabled: true,
                revoked_at: None,
                expires_at: None,
                model_rules: Vec::new(),
                model_rules_mode: phoebis_store::RulesMode::default(),
                long_context_twins: false,
                companion_permissions: phoebis_store::CompanionPermissions::default(),
                body_capture_hours: None,
                secret_digest: vec![0; 32],
                prefix: "00000000".into(),
                incarnation: 1,
                created_at: 0,
                updated_at: 0,
                rotated_at: None,
                last_used_at: None,
                retired_secret_last_used_at: None,
                feature_accounts: phoebis_store::KeyFeatureAccounts::default(),
            }],
            members: vec![member("a"), member("o")],
            pools: vec![shape(phoebis_store::PoolRow {
                keepalive_json: serde_json::to_string(&policy).unwrap(),
                prefer_subscription: false,
                ..phoebis_store::PoolRow::for_tests("main")
            })],
            ..phoebis_store::RegistryLoad::default()
        };
        let snapshot = Arc::new(RegistrySnapshot::from_load(load, [0; 32], 0, 1));
        RouterView {
            budgets: BTreeSet::new(),
            canonical: HashMap::new(),
            cooled: BTreeMap::new(),
            credits: BTreeSet::new(),
            line_windows: Vec::new(),
            overage: if o_in_overage {
                BTreeSet::from(["o".to_string()])
            } else {
                BTreeSet::new()
            },
            pins: HashMap::new(),
            policies: pool_policies(&snapshot),
            snapshot,
            spent: BTreeSet::new(),
            spent_moves: HashSet::new(),
            spent_windows: Vec::new(),
        }
    }

    /// An observation whose recipe `make_recipe` built from a body sent in fast mode, or at standard speed.
    fn observation(fast: bool) -> Observation {
        let speed = if fast { r#""speed":"fast","# } else { "" };
        let body = format!(
            r#"{{"model":"claude-opus-5-5",{speed}"max_tokens":1024,"messages":[{{"role":"user","content":"hi"}}]}}"#
        );
        let recipe = make_recipe(&[], body.as_bytes(), "claude-opus-5-5", 1 << 20).unwrap();
        assert_eq!(recipe.fast, fast, "{body}");
        Observation {
            id: "r".into(),
            attempt: 1,
            started: 0,
            received_at: 0,
            recipe,
            ready: true,
            expected: 2_000,
            ttl_ms: 0,
            prior: None,
            poisoned: false,
            dispatched_ms: None,
            funding: AttemptFunding::default(),
            prev_req: None,
            client: RowClient::default(),
        }
    }

    /// The gate's answer for `main` holding a recipe of that speed answered on `account`, with no pin in the view.
    fn gated_at(view: &RouterView, account: &str, fast: bool) -> Option<Gate> {
        let mut warming = holding(Some(holder(account, 1)));
        warming.current = Some(observation(fast));
        gate_of(view, &mut warming).err()
    }

    /// A recipe's ceilings read the price set its prompt selects, its length the tokens the cache evidence counted: the
    /// fixture's body is under a hundred bytes, and its 2,000 tokens put it over the threshold.
    #[test]
    fn a_recipes_ceilings_read_the_price_set_its_prompt_tokens_select() {
        let pricing = phoebis_ledger::PriceRevisions::from_yaml(
            r#"
revisions:
  - effective: 2026-01-01
    models:
      claude-opus-5-5:
        input: 4
        cache_write_5m: 1.25
        cache_write_1h: 2
        cache_read: 0.1
        output: 20
        long_context: {over: 1000, input: 8, cache_write_5m: 2.5, cache_write_1h: 4, cache_read: 0.5, output: 40}
"#,
            "test",
        )
        .unwrap();
        let rows = FactorRows::of(pricing.latest(), &PlanTables::shipped(), 0);
        let timing = KeepaliveTiming::default();
        let mut warming = AgentWarming::new(0, timing);
        warming.holder = Some(holder("a", 1));
        warming.canonical_model = "claude-opus-5-5".into();
        warming.current = Some(observation(false));
        let policy = KeepalivePolicy::default();
        let break_even = |warming: &AgentWarming| {
            ceilings_for(warming, &policy, &pool_view(false), &rows).break_even_ms
        };
        assert_eq!(
            break_even(&warming),
            960_000,
            "over the threshold the long-context cells' 0.5 against 2.5 break even after 16 minutes"
        );
        warming.current.as_mut().unwrap().expected = 1_000;
        assert_eq!(
            break_even(&warming),
            2_760_000,
            "at the threshold the standard cells' 0.1 against 1.25 break even after 46 minutes"
        );
    }

    #[test]
    fn a_fast_recipe_passes_a_plan_window_hold_takes_no_overage_hold_and_holds_on_a_fast_row() {
        let cooled = |scope: &str, window: &str| RouterView {
            cooled: BTreeMap::from([(
                ("o".to_string(), CooldownScope::parse(scope).unwrap()),
                window.to_string(),
            )]),
            ..pool_view(false)
        };
        let plan_window = cooled("account", "five_hour");
        assert_eq!(
            (
                gated_at(&plan_window, "o", true),
                gated_at(&plan_window, "o", false)
            ),
            (None, Some(Gate::Hold(Reason::Cooled))),
            "an account row on a plan window holds the standard recipe alone"
        );
        let fast_row = cooled("fast", "fast");
        assert_eq!(
            (
                gated_at(&fast_row, "o", true),
                gated_at(&fast_row, "o", false)
            ),
            (Some(Gate::Hold(Reason::Cooled)), None),
            "the fast lane's row holds the fast recipe alone"
        );
        let overage = pool_view_under(true, OveragePolicy::Never);
        assert_eq!(
            (
                gated_at(&overage, "o", true),
                gated_at(&overage, "o", false)
            ),
            (None, Some(Gate::Hold(Reason::Overage))),
            "plan overage holds the standard recipe alone"
        );
    }

    #[test]
    fn the_gate_holds_on_a_cooldown_row_exactly_when_the_routers_rule_does() {
        // Each row's pair is whether the row holds a standard recipe and a fast one.
        let rows = [
            ("account", "five_hour", (true, false)),
            ("account", "seven_day", (true, false)),
            ("account", "seven_day_fable", (true, false)),
            ("account", "retry_after", (true, true)),
            ("fast", "fast", (false, true)),
            ("model:claude-opus-5-5", "retry_after", (true, true)),
            ("model:claude-sonnet-5", "retry_after", (false, false)),
        ];
        for (scope, window, holds) in rows {
            let view = RouterView {
                cooled: BTreeMap::from([(
                    ("o".to_string(), CooldownScope::parse(scope).unwrap()),
                    window.to_string(),
                )]),
                ..pool_view(false)
            };
            assert_eq!(
                (
                    gated_at(&view, "o", false) == Some(Gate::Hold(Reason::Cooled)),
                    gated_at(&view, "o", true) == Some(Gate::Hold(Reason::Cooled))
                ),
                holds,
                "{scope} at {window}"
            );
        }
    }

    /// `main` of session `s` holding a standard recipe last answered on `holder`.
    fn holding(holder: Option<Holder>) -> AgentWarming {
        let mut warming = AgentWarming::new(0, KeepaliveTiming::default());
        warming.holder = holder;
        warming.canonical_model = "claude-opus-5-5".into();
        warming.current = Some(observation(false));
        warming
    }

    /// `pool_view` with `main`'s pin on `account` under `incarnation`.
    fn pinned_on(account: &str, incarnation: u64) -> RouterView {
        RouterView {
            pins: HashMap::from([(
                PinKey::new("k", "s", "main", "claude-opus-5-5"),
                holder(account, incarnation),
            )]),
            ..pool_view(false)
        }
    }

    /// The gate's whole answer for main with the record `warming` under `view`, after the policy's refresh.
    fn gate_of(view: &RouterView, warming: &mut AgentWarming) -> Result<Holder, Gate> {
        gate_until(view, warming, None)
    }

    /// `gate_of` for a recipe probed up to `until`, `None` where no instant stands.
    fn gate_until(
        view: &RouterView,
        warming: &mut AgentWarming,
        until: Option<i64>,
    ) -> Result<Holder, Gate> {
        gate_for(view, &Agent::new("main", "k", 1, 0), warming, until, 0)
    }

    /// The gate's whole answer at `now` for `agent` with the record `warming`, probed up to `until`.
    fn gate_for(
        view: &RouterView,
        agent: &Agent,
        warming: &mut AgentWarming,
        until: Option<i64>,
        now: i64,
    ) -> Result<Holder, Gate> {
        refresh_policy(view, agent, warming).and_then(|(pool, policy, _)| {
            gate(view, agent, warming, false, "s", pool, policy, until, now).map_err(Gate::Hold)
        })
    }

    fn holder(account: &str, incarnation: u64) -> Holder {
        Holder {
            account_id: account.into(),
            incarnation,
        }
    }

    #[test]
    fn a_due_probe_holds_while_its_pin_stands_on_another_holder() {
        assert_eq!(
            gate_of(&pinned_on("o", 1), &mut holding(Some(holder("a", 1)))),
            Err(Gate::Hold(Reason::PinMoved)),
            "a pin on another account holds the recipe rather than writing its prompt cold there"
        );
        assert_eq!(
            gate_of(&pinned_on("a", 1), &mut holding(Some(holder("a", 1)))),
            Ok(holder("a", 1)),
            "a pin on the recipe's own holder lets the probe run there"
        );
        assert_eq!(
            gate_of(&pinned_on("a", 2), &mut holding(Some(holder("a", 1)))),
            Err(Gate::Hold(Reason::PinMoved)),
            "a pin on the same id paired again is another holder"
        );
    }

    #[test]
    fn a_probe_pinned_on_a_seat_at_its_spend_cap_holds_as_spent() {
        let spent = RouterView {
            spent: BTreeSet::from(["a".to_string()]),
            ..pool_view(false)
        };
        assert_eq!(
            (
                gated_at(&spent, "a", false),
                gated_at(&pool_view(false), "a", false)
            ),
            (Some(Gate::Hold(Reason::Spent)), None)
        );
    }

    #[test]
    fn a_fast_recipe_holds_on_blocked_credits_and_a_standard_one_passes() {
        let blocked = RouterView {
            credits: BTreeSet::from(["a".to_string()]),
            ..pool_view(false)
        };
        assert_eq!(
            (
                gated_at(&blocked, "a", true),
                gated_at(&blocked, "a", false)
            ),
            (Some(Gate::Hold(Reason::Credits)), None)
        );
    }

    /// `view` with main's pin on `pin`, named among the pins that the spent rule would move, and `o`'s `window` listed
    /// as spent until `reset`.
    fn spent_on(view: RouterView, pin: &str, window: &str, reset: Option<i64>) -> RouterView {
        let pins = pinned_on(pin, 1).pins;
        RouterView {
            spent_moves: pins.keys().cloned().collect(),
            pins,
            spent_windows: vec![("o".to_string(), window.to_string(), reset)],
            ..view
        }
    }

    #[test]
    fn a_spent_window_holds_the_probe_of_its_own_accounts_pin_alone_and_of_a_recipe_whose_model_draws_it_alone(
    ) {
        let end = 1_800_000;
        let on_o = || holding(Some(holder("o", 1)));
        assert_eq!(
            (
                gate_until(
                    &spent_on(pool_view(false), "o", "seven_day", Some(end + 1)),
                    &mut on_o(),
                    Some(end)
                ),
                gate_until(
                    &spent_on(pool_view(false), "o", "seven_day_fable", Some(end + 1)),
                    &mut on_o(),
                    Some(end)
                ),
                gate_until(
                    &spent_on(pool_view(false), "a", "seven_day", Some(end + 1)),
                    &mut holding(Some(holder("a", 1))),
                    Some(end)
                )
            ),
            (
                Err(Gate::Hold(Reason::Spent)),
                Ok(holder("o", 1)),
                Ok(holder("a", 1))
            ),
            "the Opus recipe draws no Fable week, and the pin on `a` reads no window of `o`"
        );
    }

    #[test]
    fn a_fast_recipe_on_an_account_whose_window_reads_spent_past_the_idle_limit_probes() {
        let end = 1_800_000;
        let mut fast = holding(Some(holder("o", 1)));
        fast.current = Some(observation(true));
        assert_eq!(
            gate_until(
                &spent_on(pool_view(false), "o", "seven_day", Some(end + 1)),
                &mut fast,
                Some(end)
            ),
            Ok(holder("o", 1))
        );
    }

    #[test]
    fn a_pin_whose_window_reads_spent_past_the_idle_limit_probes_in_a_pool_whose_spent_rule_is_off()
    {
        let end = 1_800_000;
        let spent_rule_off = pool_view_with(false, |pool| PoolRow {
            shedding: phoebis_store::Shedding {
                migrate_when_spent: false,
                ..pool.shedding
            },
            ..pool
        });
        assert_eq!(
            gate_until(
                &spent_on(spent_rule_off, "o", "seven_day", Some(end + 1)),
                &mut holding(Some(holder("o", 1))),
                Some(end)
            ),
            Ok(holder("o", 1))
        );
    }

    #[test]
    fn a_recipe_that_no_idle_limit_ends_is_held_by_a_spent_window_that_names_no_reset_and_by_no_dated_one(
    ) {
        let on_o = || holding(Some(holder("o", 1)));
        assert_eq!(
            (
                gate_until(
                    &spent_on(pool_view(false), "o", "seven_day", None),
                    &mut on_o(),
                    None
                ),
                gate_until(
                    &spent_on(pool_view(false), "o", "seven_day", Some(1_800_001)),
                    &mut on_o(),
                    None
                )
            ),
            (Err(Gate::Hold(Reason::Spent)), Ok(holder("o", 1)))
        );
    }

    #[test]
    fn under_allow_a_pin_that_the_spent_rule_would_not_move_probes_while_its_window_reads_spent_past_the_idle_limit(
    ) {
        let end = 1_800_000;
        let unmoved = RouterView {
            spent_moves: HashSet::new(),
            ..spent_on(pool_view(false), "o", "seven_day", Some(end + 1))
        };
        assert_eq!(
            gate_until(&unmoved, &mut holding(Some(holder("o", 1))), Some(end)),
            Ok(holder("o", 1)),
            "the account can serve the next turn in overage, so the probe keeps its cache"
        );
    }

    #[test]
    fn a_pin_that_the_spent_rule_would_not_move_holds_where_its_accounts_extra_usage_reads_blocked_and_under_never(
    ) {
        let end = 1_800_000;
        let unmoved = |view: RouterView| RouterView {
            spent_moves: HashSet::new(),
            ..spent_on(view, "o", "seven_day", Some(end + 1))
        };
        let blocked = RouterView {
            credits: BTreeSet::from(["o".to_string()]),
            ..pool_view(false)
        };
        assert_eq!(
            (
                gate_until(
                    &unmoved(blocked),
                    &mut holding(Some(holder("o", 1))),
                    Some(end)
                ),
                gate_until(
                    &unmoved(pool_view_under(false, OveragePolicy::Never)),
                    &mut holding(Some(holder("o", 1))),
                    Some(end)
                )
            ),
            (Err(Gate::Hold(Reason::Spent)), Err(Gate::Hold(Reason::Spent))),
            "neither blocked extra usage nor a pool under `never` serves the turn on `o` in overage"
        );
    }

    #[test]
    fn a_line_holds_a_probe_by_its_kind() {
        let end = 1_800_000;
        // `o` at the Fable line of `main` until past `end`, refusing where `refuses` says so, with the pin of main on
        // `model` named among the pins that the spent rule would move where `moved` says so.
        let at_line = |refuses: bool, moved: bool, model: &str| RouterView {
            line_windows: vec![LineWindow {
                pool_id: "main".into(),
                account_id: "o".into(),
                window: "seven_day".into(),
                reset: Some(end + 1),
                line: Line::Fable,
                refuses,
            }],
            spent_moves: if moved {
                HashSet::from([PinKey::new("k", "s", "main", model)])
            } else {
                HashSet::new()
            },
            ..pool_view(false)
        };
        let opus = "claude-opus-5-5";
        let fable = "claude-fable-5-1";
        let on_o = |model: &str| {
            let mut warming = holding(Some(holder("o", 1)));
            warming.canonical_model = model.into();
            warming
        };
        assert_eq!(
            (
                gate_until(&at_line(false, true, opus), &mut on_o(opus), Some(end)),
                gate_until(&at_line(false, false, opus), &mut on_o(opus), Some(end)),
                gate_until(&at_line(true, false, opus), &mut on_o(opus), Some(end)),
                gate_until(&at_line(true, true, fable), &mut on_o(fable), Some(end))
            ),
            (
                Err(Gate::Hold(Reason::Spent)),
                Ok(holder("o", 1)),
                Err(Gate::Hold(Reason::Spent)),
                Ok(holder("o", 1))
            ),
            "a steering line holds a pin that the spent rule moves, a refusing line each pin, and no Fable line a Fable pin"
        );
    }

    #[test]
    fn a_ceiling_line_on_the_fable_week_holds_a_fable_probe_and_leaves_an_opus_probe() {
        let end = 1_800_000;
        let view = RouterView {
            line_windows: vec![LineWindow {
                pool_id: "main".into(),
                account_id: "o".into(),
                window: "seven_day_fable".into(),
                reset: Some(end + 1),
                line: Line::Ceiling,
                refuses: true,
            }],
            ..pool_view(false)
        };
        let on_o = |model: &str| {
            let mut warming = holding(Some(holder("o", 1)));
            warming.canonical_model = model.into();
            warming
        };
        assert_eq!(
            (
                gate_until(&view, &mut on_o("claude-fable-5-1"), Some(end)),
                gate_until(&view, &mut on_o("claude-opus-5-5"), Some(end))
            ),
            (Err(Gate::Hold(Reason::Spent)), Ok(holder("o", 1))),
            "the Fable model draws the Fable week, and the Opus model draws no Fable week"
        );
    }

    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    /// The instant the parked agents were last active at.
    const ACTIVE: i64 = 10 * HOUR;

    /// `id` of an attended session, last active at `ACTIVE` and parked on `park` since then.
    fn parked(id: &str, park: Park) -> Agent {
        let mut agent = Agent::new(id, "k", 1, ACTIVE);
        agent.state = AgentState::Parked;
        agent.park = Some(HeldPark {
            began: ACTIVE,
            park,
        });
        agent
    }

    /// `gate_parked_in` for `agent` of an attended session.
    fn gate_parked(agent: &Agent, reset: i64, now: i64) -> Result<Holder, Gate> {
        gate_parked_in(agent, true, reset, now)
    }

    /// The gate's answer at `now` for `agent` of a session that `attended` says is attended or not, holding a standard
    /// recipe on `o`, handed the instant that `probes_until` reads for it under an idle window of 30 minutes, a parked
    /// limit of 2 hours and a horizon of 1 hour, in a pool under `never` whose `o` reads its 7-day window spent until
    /// `reset`.
    fn gate_parked_in(agent: &Agent, attended: bool, reset: i64, now: i64) -> Result<Holder, Gate> {
        let ceilings = Ceilings {
            idle_ms: 30 * MINUTE,
            parked_ms: 2 * HOUR,
            horizon_ms: HOUR,
            break_even_ms: 2 * HOUR,
            idle_share: 0.0,
        };
        let idle_end = idle_ends_at(agent, attended, None, &ceilings, now);
        let view = spent_on(
            pool_view_under(false, OveragePolicy::Never),
            "o",
            "seven_day",
            Some(reset),
        );
        gate_for(
            &view,
            agent,
            &mut holding(Some(holder("o", 1))),
            probes_until(
                agent,
                agent.last_activity,
                attended,
                idle_end,
                &ceilings,
                now,
            ),
            now,
        )
    }

    #[test]
    fn main_past_its_idle_window_on_a_wake_inside_the_horizon_is_held_by_a_spent_window_that_resets_past_the_wake(
    ) {
        let now = ACTIVE + HOUR;
        let wake = now + 30 * MINUTE;
        let main = parked("main", Park::new(ParkKind::Scheduled, None, Some(wake)));
        assert_eq!(
            (
                gate_parked(&main, wake + 1, now),
                gate_parked(&main, wake - 1, now)
            ),
            (Err(Gate::Hold(Reason::Spent)), Ok(holder("o", 1)))
        );
    }

    /// Nothing reports the parks of a session that is not attended, so its idle end alone bounds the probes, and a
    /// reset between that end and the wake holds.
    #[test]
    fn main_of_a_session_that_is_not_attended_is_held_by_a_spent_window_that_resets_between_its_idle_end_and_its_wake(
    ) {
        let now = ACTIVE + 10 * MINUTE;
        let main = parked(
            "main",
            Park::new(ParkKind::Scheduled, None, Some(ACTIVE + 50 * MINUTE)),
        );
        assert_eq!(
            gate_parked_in(&main, false, ACTIVE + 40 * MINUTE, now),
            Err(Gate::Hold(Reason::Spent))
        );
    }

    #[test]
    fn main_inside_its_idle_window_on_a_wake_beyond_the_horizon_is_held_by_a_spent_window_that_resets_past_the_idle_end(
    ) {
        let now = ACTIVE + 10 * MINUTE;
        let main = parked(
            "main",
            Park::new(ParkKind::Scheduled, None, Some(ACTIVE + 80 * MINUTE)),
        );
        assert_eq!(
            gate_parked(&main, ACTIVE + 40 * MINUTE, now),
            Err(Gate::Hold(Reason::Spent)),
            "the wake 70 minutes ahead lies past the horizon of 1 hour, so the idle end at 30 minutes bounds the probes"
        );
    }

    #[test]
    fn a_subagent_on_a_background_park_is_held_by_a_spent_window_that_resets_past_its_parked_limit()
    {
        let now = ACTIVE + 30 * MINUTE;
        let parked_end = ACTIVE + 2 * HOUR;
        let sub = parked("sub", Park::new(ParkKind::Background, None, None));
        assert_eq!(
            (
                gate_parked(&sub, parked_end + 1, now),
                gate_parked(&sub, parked_end - 1, now)
            ),
            (Err(Gate::Hold(Reason::Spent)), Ok(holder("o", 1)))
        );
    }

    #[test]
    fn a_busy_subagent_is_held_by_a_spent_window_that_resets_past_its_parked_ceiling() {
        let now = ACTIVE + 30 * MINUTE;
        let ceiling_end = ACTIVE + 2 * HOUR;
        let mut sub = Agent::new("sub", "k", 1, ACTIVE);
        sub.state = AgentState::Busy;
        assert_eq!(
            (
                gate_parked(&sub, ceiling_end + 1, now),
                gate_parked(&sub, ceiling_end - 1, now)
            ),
            (Err(Gate::Hold(Reason::Spent)), Ok(holder("o", 1)))
        );
    }

    #[test]
    fn a_subagent_on_a_background_park_is_held_by_a_spent_window_that_resets_past_its_deadline_inside_its_parked_limit(
    ) {
        let sub = parked(
            "sub",
            Park::new(ParkKind::Background, Some(ACTIVE + HOUR), None),
        );
        assert_eq!(
            gate_parked(&sub, ACTIVE + 90 * MINUTE, ACTIVE + 30 * MINUTE),
            Err(Gate::Hold(Reason::Spent)),
            "the command's deadline at 1 hour ends the park's probes ahead of its parked limit at 2 hours"
        );
    }
}
