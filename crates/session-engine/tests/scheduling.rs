//! A due probe waits while its account is cooled, in overage, paused, or reauth-marked, and runs once the condition
//! clears. The due time follows the entry's expiry, and the idle limits follow the pool's policy.
mod common;
use common::*;
use phoebis_ledger::{
    hour_of, member_spends, read_rollups, BudgetedMember, PriceRevisions, Record, RollupSelect,
};
use phoebis_relay::Accounting;
use phoebis_routing::{
    lane_key, resolve, ClientClass, EvidenceSource, OverageEvidence, PinRef, Portability, Report,
    SelectRequest, SelectResult, UtilizationSample, WindowReading, WindowSource, SEVEN_DAY,
};
use phoebis_session_engine::{KeepalivePolicy, KeepaliveTiming, Reason, RecipeState, LEASE_MS};
use phoebis_store::{
    AccountKind, AccountState, BudgetPeriod, Cancellation, CooldownRow, CooldownScope, MemberWrite,
    OveragePolicy, StateCause,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

async fn armed(spec: RigSpec) -> Rig {
    let mut r = rig(spec).await;
    r.observe("main").await;
    r
}

#[tokio::test]
async fn a_cooled_account_holds_the_probe_until_the_cooldown_clears() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    let until = r.now() + 600_000;
    r.h.router
        .report(Report::Cooldown {
            account_id: "a".into(),
            row: CooldownRow {
                account_id: "a".into(),
                scope: CooldownScope::Account,
                until,
                set_at: r.now(),
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            lifecycle_generation: 1,
            credential_generation: 1,
            incarnation: 1,
        })
        .await;
    settled(&r, |r| async move {
        r.h.router
            .cooldowns()
            .await
            .unwrap()
            .iter()
            .any(|c| c.account_id == "a")
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Cooled)
    );
    assert_eq!(r.up.requests().len(), 1, "nothing went upstream");
    r.h.router
        .clear_cooldown("a", CooldownScope::Account)
        .await
        .unwrap();
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (1, Reason::Scheduled),
        "the probe ran once the account was clear"
    );
}

/// An entry the engine knows has expired is not probed: a probe past the expiry would warm nothing. The probe the
/// recipe already sent, which no request answered, settles wasted under the lapse.
#[tokio::test]
async fn a_recipe_whose_entry_lapsed_is_held_under_expired_and_sends_no_probe() {
    let mut r = armed(RigSpec::default()).await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").probes_today,
        1,
        "the one probe before the lapse"
    );
    let sent = r.up.requests().len();
    r.advance(20 * MINUTE);
    r.step().await;
    let status = r.view("main");
    assert_eq!(
        (status.probes_today, status.cause, status.next_probe_at),
        (1, Reason::Expired, None),
        "{status:?}"
    );
    assert_eq!(r.up.requests().len(), sent, "no request after the lapse");
    r.engine.flush_persisted().await;
    let wasted = wait_for(std::time::Duration::from_secs(5), || {
        let rows =
            r.db.read_blocking(|c| {
                read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        let wasted: u64 = rows
            .iter()
            .filter_map(|row| row.wasted_probe_reasons.get("expired"))
            .sum();
        (wasted > 0).then_some(wasted)
    })
    .await;
    assert_eq!(wasted, 1, "the unanswered probe carries the lapse's label");
    // Drained rather than polled: a second skip row landing late must not read as one.
    r.ledger.clone().shutdown().await.unwrap();
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.probes_skipped).sum::<u64>(),
        1,
        "the lapse counts the probe it withheld, with no hold behind it"
    );
    // A fast recipe's skip files under the account, the pool and the speed it was retained with, read before the
    // lapse drops the recipe, never under an empty id.
    let mut r = rig(RigSpec::default()).await;
    let fast = BODY.replacen('{', r#"{"speed":"fast","#, 1);
    r.engine.observe(r.observed("fast", "main", &fast));
    r.engine.observe(r.selected("fast", "a"));
    r.engine.observe(r.complete(
        "fast",
        phoebis_bus::Outcome::Succeeded,
        Some(phoebis_bus::Usage {
            cache_write_5m_tokens: Some(2_000),
            ..Default::default()
        }),
    ));
    r.advance(20 * MINUTE);
    r.step().await;
    assert_eq!(r.view("main").cause, Reason::Expired);
    r.ledger.clone().shutdown().await.unwrap();
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    let skipped: Vec<(&str, &str, &str, u64)> = rows
        .iter()
        .filter(|row| row.probes_skipped > 0)
        .map(|row| {
            (
                row.account_id.as_str(),
                row.pool_id.as_str(),
                row.speed.as_str(),
                row.probes_skipped,
            )
        })
        .collect();
    assert_eq!(skipped, [("a", "main", "fast", 1)]);
}

/// A hold that outlasts the entry never ends in a probe: once the entry has expired the recipe is held under
/// `expired` before the gate is read, and the skip the hold already counted for its withheld probe stays one.
#[tokio::test]
async fn a_hold_lifted_after_the_expiry_sends_no_probe() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    cool_account(&r).await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Cooled)
    );
    // The entry written at the start expired at 300 s; the cooldown lifts after it.
    r.advance(60_000);
    r.h.router
        .clear_cooldown("a", CooldownScope::Account)
        .await
        .unwrap();
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Expired)
    );
    assert_eq!(r.up.requests().len(), 1, "only the arming request went out");
    r.engine.flush_persisted().await;
    // Drained rather than polled: a second skip row landing late must not read as one.
    r.ledger.clone().shutdown().await.unwrap();
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.probes_skipped).sum::<u64>(),
        1,
        "one withheld probe, counted by the hold"
    );
}

/// A probe the router refused while its ledger was behind holds under `ledger_behind` and goes again after the
/// answer's wait, with no failure counted. The entry's own expiry still bounds the re-sends: when the ledger catches
/// up only after it, no probe goes out and the recipe ends under `expired`, as under any other hold.
#[tokio::test]
async fn a_ledger_behind_hold_lifted_after_the_expiry_sends_no_probe() {
    let behind = Arc::new(AtomicBool::new(false));
    let reading = behind.clone();
    let mut r = armed(RigSpec {
        accounting: Some(Arc::new(move |_| Accounting {
            behind: reading.load(Ordering::SeqCst),
        })),
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    behind.store(true, Ordering::SeqCst);
    r.advance(270_000);
    r.step().await;
    let status = r.view("main");
    assert_eq!(
        (
            status.probes_today,
            status.cause,
            r.saved("main").await["failures"].clone(),
            status.next_probe_at
        ),
        (
            1,
            Reason::LedgerBehind,
            serde_json::json!(0),
            Some(r.now() + 5_000)
        ),
        "held for the answer's five seconds"
    );
    r.advance(5_000);
    r.step().await;
    let status = r.view("main");
    assert_eq!(
        (
            status.probes_today,
            status.cause,
            r.saved("main").await["failures"].clone(),
            status.next_probe_at
        ),
        (
            2,
            Reason::LedgerBehind,
            serde_json::json!(0),
            Some(r.now() + 5_000)
        ),
        "sent again after the wait, and refused again"
    );
    // The entry written at the start expired at 300 s; the ledger catches up after it.
    r.advance(30_000);
    behind.store(false, Ordering::SeqCst);
    r.step().await;
    let status = r.view("main");
    assert_eq!(
        (status.probes_today, status.cause, status.next_probe_at),
        (2, Reason::Expired, None)
    );
    assert_eq!(
        r.up.requests().len(),
        1,
        "only the arming request went out: both refusals stopped at the router"
    );
}

/// A rig whose pool runs under `policy`, its account `a` reported in overage, at the tick main's first probe is due.
async fn in_overage_at_the_due_probe(policy: OveragePolicy) -> Rig {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        pool: PoolSpec {
            overage_policy: policy,
            ..PoolSpec::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.h.router
        .report(Report::Overage {
            account_id: "a".into(),
            evidence: OverageEvidence {
                in_use: true,
                since: Some(r.now()),
                // Ahead of the `now` the gate reads after the advance below: this test is about the policy,
                // not the predicate's own reset or fallback handling.
                reset: Some(r.now() + 1_000_000),
                observed_at: r.now(),
                source: EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    settled(&r, |r| async move {
        r.h.router
            .overage("a")
            .await
            .unwrap()
            .is_some_and(|e| e.in_use)
    })
    .await;
    r.advance(270_000);
    r.step().await;
    r
}

#[tokio::test]
async fn overage_under_prefer_plan_holds_and_under_allow_does_not() {
    for policy in [OveragePolicy::PreferPlan, OveragePolicy::Never] {
        let mut r = in_overage_at_the_due_probe(policy).await;
        let status = r.view("main");
        assert_eq!(
            (policy, status.probes_today, status.cause),
            (policy, 0, Reason::Overage)
        );
        r.h.router
            .report(Report::Overage {
                account_id: "a".into(),
                evidence: OverageEvidence {
                    in_use: false,
                    since: None,
                    reset: None,
                    observed_at: r.now() + 1,
                    source: EvidenceSource::Head,
                    incarnation: 1,
                },
                incarnation: 1,
            })
            .await;
        settled(&r, |r| async move {
            r.h.router
                .overage("a")
                .await
                .unwrap()
                .is_none_or(|e| !e.in_use)
        })
        .await;
        r.step().await;
        assert_eq!(
            r.view("main").probes_today,
            1,
            "{policy:?}: ran once the overage ended"
        );
    }
    let status = in_overage_at_the_due_probe(OveragePolicy::Allow)
        .await
        .view("main");
    assert_eq!((status.probes_today, status.cause), (1, Reason::Scheduled));
}

#[tokio::test]
async fn a_usage_based_member_under_prefer_plan_holds_under_its_budget_and_never_for_overage() {
    let mut r = armed(RigSpec {
        accounts: vec![oauth("a", "sk-ant-oat01-AAAA", 0), api_key("b", B, 1)],
        pool: PoolSpec {
            overage_policy: OveragePolicy::PreferPlan,
            ..PoolSpec::default()
        },
        ..RigSpec::default()
    })
    .await;
    r.h.store
        .set_profile(
            "a",
            r#"{"organization":{"rate_limit_tier":"default_claude_zero"}}"#,
            &phoebis_store::SubscriptionRow {
                tier: Some("default_claude_zero".into()),
                ..phoebis_store::SubscriptionRow::default()
            },
        )
        .unwrap();
    // The reload publishes the class and the budget together, and the writer's own read after it lands first, so
    // the spend reported below is the one the gate reads.
    with_budget_member(&r).await;
    settled(&r, |r| async move {
        r.h.router
            .member_spends()
            .await
            .unwrap()
            .iter()
            .any(|row| row.account_id == "a")
    })
    .await;
    plant_usage_based_spend(&r, "over-budget", 5.01).await;
    settled(&r, |r| async move {
        r.h.router
            .member_spends()
            .await
            .unwrap()
            .iter()
            .any(|row| row.account_id == "a" && row.spent_usd >= 5.0)
    })
    .await;
    // The overage family of a head as a leg reports it for an account it reads as a plan seat.
    r.h.router
        .report(Report::Overage {
            account_id: "a".into(),
            evidence: OverageEvidence {
                in_use: true,
                since: Some(r.now()),
                reset: Some(r.now() + 1_000_000),
                observed_at: r.now(),
                source: EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    // A query queues behind the report, so its answer says the router has folded it.
    r.h.router.overage("a").await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Budget),
        "the seat's probe holds under its budget as an api_key member's does, and no overage hold reads it"
    );
    raise_budget(&r).await;
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (1, Reason::Scheduled),
        "with the budget raised the probe runs: the head's overage family held nothing"
    );
}

/// A rig whose account `a` reads its 7-day window spent until `reset_after` past main's request, under an idle limit of
/// 30 minutes, at the tick main's first probe is due. Its pool is under `allow`, and its api_key sibling `b` holds a
/// known allowance, so the spent rule would move main's pin there.
async fn week_spent_at_the_due_probe(reset_after: i64) -> Rig {
    let mut r = armed(RigSpec {
        accounts: vec![oauth("a", "sk-ant-oat01-AAAA", 0), api_key("b", B, 1)],
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 1_800,
            ..KeepalivePolicy::default()
        },
        pool: PoolSpec {
            overage_policy: OveragePolicy::Allow,
            ..PoolSpec::default()
        },
        ..RigSpec::default()
    })
    .await;
    let requested = r.now();
    week_spent_until(&r, requested + reset_after).await;
    r.advance(270_000);
    r.step().await;
    r
}

/// Reports account `a`'s 7-day window spent until `reset`, as observed now, and waits until the router holds it.
async fn week_spent_until(r: &Rig, reset: i64) {
    let observed_at = r.now();
    r.h.router
        .report(Report::Sample {
            account_id: "a".into(),
            sample: UtilizationSample {
                observed_at,
                ..UtilizationSample::default()
            }
            .with(
                SEVEN_DAY,
                WindowReading {
                    utilization: 1.0,
                    reset: Some(reset),
                    observed_at,
                    source: WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            incarnation: 1,
            source_request_id: None,
        })
        .await;
    settled(r, |r| async move {
        r.h.router
            .reported_samples()
            .await
            .unwrap()
            .iter()
            .any(|(id, sample)| id == "a" && sample.reading(SEVEN_DAY).is_some())
    })
    .await;
}

#[tokio::test]
async fn a_standard_recipe_whose_pinned_accounts_week_reads_spent_probes_where_the_reset_lies_inside_its_idle_window_and_reads_spent_past_it(
) {
    let inside = week_spent_at_the_due_probe(30 * MINUTE).await.view("main");
    let past = week_spent_at_the_due_probe(30 * MINUTE + 1)
        .await
        .view("main");
    assert_eq!(
        (
            (inside.probes_today, inside.cause),
            (past.probes_today, past.cause)
        ),
        ((1, Reason::Scheduled), (0, Reason::Spent)),
        "the idle window ends 30 minutes after main's request, and a reset at its end lies inside it"
    );
}

#[tokio::test]
async fn main_parked_on_a_wake_past_its_idle_window_probes_where_its_week_reads_spent_until_between_the_two(
) {
    let mut r = armed(RigSpec {
        accounts: vec![oauth("a", "sk-ant-oat01-AAAA", 0)],
        policy: KeepalivePolicy {
            enabled: true,
            max_idle_seconds: 1_800,
            ..KeepalivePolicy::default()
        },
        pool: PoolSpec {
            overage_policy: OveragePolicy::Never,
            ..PoolSpec::default()
        },
        ..RigSpec::default()
    })
    .await;
    let requested = r.now();
    r.report(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "scheduled",
        "wake_at": requested + 40 * MINUTE
    }))
    .await
    .unwrap();
    week_spent_until(&r, requested + 35 * MINUTE).await;
    r.advance_attended(270_000).await;
    r.step().await;
    let status = r.view("main");
    assert_eq!(
        (status.probes_today, status.cause),
        (1, Reason::Scheduled),
        "the idle window ends 30 minutes after main's request and the wake comes at 40, so the reset at 35 lies inside \
         the probes"
    );
}

/// A selection for the session `main`'s pin belongs to, through the same router handle the scheduler reads.
async fn select_main(r: &Rig) -> SelectResult {
    let pins = r.h.router.pins().await.unwrap();
    let pin = pins
        .iter()
        .find(|p| p.session_id == "session")
        .expect("observe pinned a session");
    let model = pin.model.clone();
    let snapshot = r.h.router.snapshot();
    let key = snapshot.key("desktop").unwrap();
    let candidates = resolve(&snapshot, key, &model, &model).unwrap();
    let lane = lane_key(&model, "standard", "adaptive", "-");
    r.h.router
        .select(SelectRequest {
            request_id: "r-1".into(),
            attempt: 1,
            seq: 1,
            key_id: "desktop".into(),
            key_generation: key.created_at,
            agent_id: "main".into(),
            session_id: "session".into(),
            canonical_model: model.clone(),
            folded_model: model,
            candidates,
            portability: Portability::Portable,
            bind_cause: None,
            credit_account: None,
            attempted: Vec::new(),
            now: r.now(),
            received_at: r.now(),
            fallback_ms: 60_000,
            revision: snapshot.revision,
            probe: None,
            count: false,
            request_class: None,
            context_compacted: false,
            boundaries: Arc::from([]),
            client: ClientClass::ClaudeCode,
            entrypoint: None,
            static_boundaries: Arc::from([]),
            marker: false,
            parent_agent_id: None,
            failed_over: None,
            pin_ended: false,
            keepalive_stopped: false,
            holds: Vec::new(),
            dialed: false,
            held_out: false,
            lane,
            fast: false,
            classifier: false,
            body_tokens: 0,
            effort: None,
        })
        .await
        .unwrap()
        .result
}

#[tokio::test]
async fn after_the_named_reset_passes_the_probe_is_no_longer_held_for_overage_and_selection_agrees()
{
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0), api_key("b", B, 1)],
        ..RigSpec::default()
    })
    .await;
    r.h.router
        .report(Report::Overage {
            account_id: "a".into(),
            evidence: OverageEvidence {
                in_use: true,
                since: Some(r.now()),
                reset: Some(r.now() - 1),
                observed_at: r.now(),
                source: EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    settled(&r, |r| async move {
        r.h.router
            .overage("a")
            .await
            .unwrap()
            .is_some_and(|e| e.in_use)
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (1, Reason::Scheduled),
        "the named reset has passed, so the probe is no longer held for overage"
    );
    let SelectResult::Selected(sel) = select_main(&r).await else {
        panic!("a serves the model")
    };
    assert_eq!(
        (sel.account.id.as_str(), sel.migrated, sel.in_overage),
        ("a", None, false),
        "and a selection through the same handle reads the evidence as passed too"
    );

    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0), api_key("b", B, 1)],
        ..RigSpec::default()
    })
    .await;
    r.h.router
        .report(Report::Overage {
            account_id: "a".into(),
            evidence: OverageEvidence {
                in_use: true,
                since: Some(r.now()),
                // Ahead of the `now` the gate reads after the advance below, not just of the report's own `now`.
                reset: Some(r.now() + 270_001),
                observed_at: r.now(),
                source: EvidenceSource::Head,
                incarnation: 1,
            },
            incarnation: 1,
        })
        .await;
    settled(&r, |r| async move {
        r.h.router
            .overage("a")
            .await
            .unwrap()
            .is_some_and(|e| e.in_use)
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Overage),
        "the named reset still stands, so the probe holds"
    );
    let SelectResult::Selected(sel) = select_main(&r).await else {
        panic!("a serves the model")
    };
    assert_eq!(
        (sel.account.id.as_str(), sel.migrated, sel.in_overage),
        ("a", None, true),
        "and a selection through the same handle reads the evidence as standing too; only a subscription \
         account's overage moves a pin, so the api_key pin renews"
    );
}

/// Lands a usage-based seat's priced request for `a` through the ledger's channel and waits until the router's view of
/// `a`'s spend holds it, as `plant_spend` does for an api_key account. The ledger sums an oauth member's metered rows
/// alone, so the attempt carries the kind and the class that production stamps on a usage-based seat's answer.
async fn plant_usage_based_spend(r: &Rig, id: &str, usd: f64) {
    let (request, mut attempt) = spend_of(id, r.now(), usd);
    attempt.account_kind = AccountKind::Oauth;
    attempt.usage_based = true;
    r.ledger
        .record_request(Record::Request {
            request,
            attempts: vec![attempt],
            bodies: None,
        })
        .await;
    settled(r, |r| async move {
        r.h.router
            .member_spends()
            .await
            .unwrap()
            .iter()
            .any(|row| row.account_id == "a" && row.spent_usd >= usd - 0.01)
    })
    .await;
}

/// Lands a second real request straight through the store, without the channel `plant_spend` uses, and reads `a`'s
/// current-period spend the way the ledger's own refresh would, the same query over the same rows. Reports the
/// member's spend to the router at once, with nothing awaited, so that the report queues ahead of the selection that
/// the tick spawned. A round of the ledger's own that read the file before the insert can still land behind it.
async fn plant_and_report_spend(r: &Rig, id: &str, usd: f64) {
    let (request, attempt) = spend_of(id, r.now(), usd);
    r.db.insert_request(&request, &[attempt], None).unwrap();
    let rows =
        r.db.read_blocking(|conn| {
            member_spends(
                conn,
                &[BudgetedMember {
                    pool_id: "main".into(),
                    account_id: "a".into(),
                    period: BudgetPeriod::Month,
                    metered_only: false,
                }],
                r.now(),
                &PriceRevisions::shipped(),
            )
        })
        .unwrap();
    r.h.router.report(Report::MemberSpend(rows)).await;
}

/// `a` at a budget of 5.0 beside `b`, no budget: the shorthand both budget-hold tests below seed the pool with.
async fn with_budget_member(r: &Rig) {
    r.h.store
        .set_pool_members(
            "main",
            &[
                MemberWrite {
                    account_id: "a".into(),
                    priority: 0,
                    budget_daily_usd: None,
                    budget_monthly_usd: Some(5.0),
                },
                MemberWrite {
                    account_id: "b".into(),
                    priority: 1,
                    budget_daily_usd: None,
                    budget_monthly_usd: None,
                },
            ],
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
}

/// Raises `a`'s budget past any spend this suite plants and reloads the router, so the refusal clears through the
/// budget while `a`'s reported spend stays where it was.
async fn raise_budget(r: &Rig) {
    r.h.store
        .set_pool_members(
            "main",
            &[
                MemberWrite {
                    account_id: "a".into(),
                    priority: 0,
                    budget_daily_usd: None,
                    budget_monthly_usd: Some(1_000.0),
                },
                MemberWrite {
                    account_id: "b".into(),
                    priority: 1,
                    budget_daily_usd: None,
                    budget_monthly_usd: None,
                },
            ],
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
}

/// Whether the router holds a pin for session `session` on account `a`.
async fn named_a(r: &Rig) -> bool {
    r.h.router
        .pins()
        .await
        .unwrap()
        .iter()
        .any(|p| p.session_id == "session" && p.account_id == "a")
}

#[tokio::test]
async fn a_probe_pinned_to_a_member_at_its_budget_holds_until_the_budget_no_longer_refuses() {
    let mut r = armed(RigSpec::default()).await;
    with_budget_member(&r).await;
    plant_spend(&r, "over-budget", 5.01).await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Budget)
    );
    assert_eq!(
        r.up.requests().len(),
        1,
        "nothing more went upstream than the arming request"
    );
    // The ledger's own spend for `a` still reads over 5.0 here; nothing lowers it.
    raise_budget(&r).await;
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (1, Reason::Scheduled),
        "the probe ran once the raised budget no longer refused"
    );
}

#[tokio::test]
async fn a_budget_crossed_between_the_gate_and_the_selection_holds_the_probe_and_then_releases_it()
{
    let mut r = rig(RigSpec::default()).await;
    with_budget_member(&r).await;
    // Arms the recipe on the engine's own side, with no request against the fake upstream: the same synthetic
    // path `the_due_time_follows_the_pools_lead_and_jitter` uses for a session the test builds by hand.
    r.engine.observe(r.observed("req", "main", BODY));
    r.engine.observe(r.selected("req", "a"));
    r.engine.observe(r.complete(
        "req",
        phoebis_bus::Outcome::Succeeded,
        Some(phoebis_bus::Usage {
            cache_write_5m_tokens: Some(2_000),
            ..Default::default()
        }),
    ));
    // Pins the session on `a` in the router's own state, in process and upstream-free, so the probe-only budget
    // rule (which only ever answers a request that already has a pin) has one to find.
    let snapshot = r.h.router.snapshot();
    let key = snapshot.key("desktop").unwrap();
    let candidates = resolve(&snapshot, key, "claude-sonnet-4-5", "claude-sonnet-4-5").unwrap();
    r.h.router
        .select(SelectRequest {
            request_id: "r-1".into(),
            attempt: 1,
            seq: 1,
            key_id: "desktop".into(),
            key_generation: key.created_at,
            agent_id: "main".into(),
            session_id: "session".into(),
            canonical_model: "claude-sonnet-4-5".into(),
            folded_model: "claude-sonnet-4-5".into(),
            candidates,
            portability: Portability::Portable,
            bind_cause: None,
            credit_account: None,
            attempted: Vec::new(),
            now: r.now(),
            received_at: r.now(),
            fallback_ms: 60_000,
            revision: snapshot.revision,
            probe: None,
            count: false,
            request_class: None,
            context_compacted: false,
            boundaries: Arc::from([]),
            client: ClientClass::ClaudeCode,
            entrypoint: None,
            static_boundaries: Arc::from([]),
            marker: false,
            parent_agent_id: None,
            failed_over: None,
            pin_ended: false,
            keepalive_stopped: false,
            holds: Vec::new(),
            dialed: false,
            held_out: false,
            lane: lane_key("claude-sonnet-4-5", "standard", "none", "-"),
            fast: false,
            classifier: false,
            body_tokens: 0,
            effort: None,
        })
        .await
        .unwrap();
    plant_spend(&r, "under-budget", 2.0).await;
    r.advance(270_000);
    // Drives the tick itself rather than `r.step()`: the gate passes on the view read here, and the job it
    // spawns has not run its own `select` when this returns, on the current-thread runtime the test builds.
    r.engine.step().await;
    // A second real request pushes the ledger's own sum for `a` past the budget. Relaying it here, with nothing awaited
    // in between, queues the report on the router's one command channel ahead of the spawned job's own `select`, so the
    // selection that follows reads the crossed spend. A round of the ledger's own that read the file before the insert
    // can still land behind the report, as the helper's doc says.
    plant_and_report_spend(&r, "crossing", 3.5).await;
    r.probe_answered("main").await;
    r.pump(None).await;
    assert!(
        r.up.requests().is_empty(),
        "the selection read the crossed spend, so the probe never reached the upstream"
    );
    // The held probe left nothing in flight: the probe the raised budget lets through below goes out.
    let status = r.view("main");
    assert_eq!((status.probes_today, status.cause), (1, Reason::Budget));
    assert!(named_a(&r).await, "the pin still names a");
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (1, Reason::Budget),
        "the gate holds on the view again with nothing changed: no further probe was dispatched"
    );
    assert!(r.up.requests().is_empty());
    raise_budget(&r).await;
    r.step().await;
    assert_eq!(r.view("main").cause, Reason::Scheduled);
    let sent = r.up.requests();
    assert_eq!(
        sent.len(),
        1,
        "the sole upstream request is the probe: this test sends no real one"
    );
    assert!(
        sent[0].body.windows(14).any(|w| w == b"\"max_tokens\":0"),
        "the one upstream request carries the probe's own marker, a max_tokens of zero"
    );
    assert!(named_a(&r).await, "the pin still names a");
}

/// While the ledger is degraded the selector cannot trust a budgeted member's spend and refuses a probe pinned there
/// as `budget_unknown`. That clears once the ledger recovers, so the agent retries.
#[tokio::test]
async fn a_probe_refused_for_an_unknown_budget_retries_once_the_ledger_recovers() {
    let mut r = armed(RigSpec {
        timing: KeepaliveTiming {
            retry_ms: 10_000,
            ..RigSpec::default().timing
        },
        ..RigSpec::default()
    })
    .await;
    with_budget_member(&r).await;
    // Waits out the writer's own spend refresh, whose standing report would otherwise land after the one below.
    plant_spend(&r, "under-budget", 1.0).await;
    r.h.router
        .report(Report::Accounting { degraded: true })
        .await;
    settled(&r, |r| async move {
        r.h.router.accounting_degraded().await.unwrap()
    })
    .await;
    r.advance(270_000);
    r.step().await;
    let status = r.view("main");
    assert_eq!(
        (
            status.probes_today,
            status.cause,
            status.next_probe_at.is_some()
        ),
        (1, Reason::RetryableProbeError, true),
        "{status:?}"
    );
    assert_eq!(
        r.up.requests().len(),
        1,
        "the refused probe reached no upstream"
    );
    r.h.router
        .report(Report::Accounting { degraded: false })
        .await;
    settled(&r, |r| async move {
        !r.h.router.accounting_degraded().await.unwrap()
    })
    .await;
    r.advance(10_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (2, Reason::Scheduled),
        "the retry ran once the ledger recovered"
    );
    assert!(named_a(&r).await, "the pin still names a");
}

#[tokio::test]
async fn a_paused_or_reauth_marked_account_serves_no_probe() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.h.store.set_enabled("a", false, "test").unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Paused)
    );
    r.h.store.set_enabled("a", true, "test").unwrap();
    r.h.store
        .set_state("a", AccountState::ReauthRequired, StateCause::Operator)
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Reauth)
    );
    r.h.store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    assert_eq!(r.view("main").probes_today, 1);
    assert_eq!(r.engine.reasons().get(&Reason::Paused).copied(), Some(1));
}

/// The rig's five-minute recipe is due 270 s after its request, and its interval, the TTL less the lead, is 270 s. A
/// probe whose interval ends at the pinned account's subscription end goes out and stays on `a`, and one whose
/// interval passes the end is held, since the cache it would write dies at the end.
#[tokio::test]
async fn a_probe_whose_interval_passes_the_subscription_end_is_held_and_one_ending_at_it_is_sent() {
    let mut r = armed(RigSpec::default()).await;
    let due = r.now() + 270_000;
    r.h.store
        .set_canceled(
            "a",
            Cancellation::On {
                ends_at: Some(due + 270_000),
            },
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (1, Reason::Scheduled),
        "the probe whose interval ends at the end went out"
    );
    assert_eq!(r.up.requests().len(), 2, "the probe reached the upstream");
    assert!(named_a(&r).await, "the pin still names a");

    let mut r = armed(RigSpec::default()).await;
    let due = r.now() + 270_000;
    r.h.store
        .set_canceled(
            "a",
            Cancellation::On {
                ends_at: Some(due + 269_999),
            },
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::IneligibleCredential),
        "the probe whose interval passes the end was held"
    );
    assert_eq!(
        r.up.requests().len(),
        1,
        "nothing more went upstream than the arming request"
    );
}

/// A gate's hold that lands on a paused recipe re-arms nothing, and the row reads `paused` with the hold's cause. A
/// paused recipe has no due time for the interval hold to read, so the ended term alone gives it the cause
/// `ineligible_credential`.
#[tokio::test]
async fn a_paused_recipe_on_an_account_whose_term_ended_reads_paused_under_ineligible_credential() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.up.push_credential_rule(A, "/v1/messages", probe_answer(100, 0));
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (
            r.saved("main").await["paused"].clone(),
            r.view("main").cause
        ),
        (serde_json::json!(true), Reason::PartialCacheCoverage),
        "the probe's answer paused the recipe"
    );
    r.h.store
        .set_canceled(
            "a",
            Cancellation::On {
                ends_at: Some(r.now() + 1_000),
            },
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(10_000);
    r.step().await;
    let row = r
        .engine
        .recipes()
        .into_iter()
        .find(|v| v.agent_id == "main")
        .expect("a row for main");
    assert_eq!(
        (row.state, row.cause),
        (RecipeState::Paused, Reason::IneligibleCredential)
    );
    assert_eq!(
        r.up.requests().len(),
        2,
        "nothing more went upstream than the arming request and the paused probe"
    );
}

#[tokio::test]
async fn affinity_off_or_short_stops_probing_until_raised() {
    let mut r = armed(RigSpec::default()).await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.affinity_ttl_seconds = 120;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::AffinityTooShort)
    );
    pool.affinity_ttl_seconds = 0;
    r.h.store
        .update_pool(
            &pool,
            r.h.store.pool("main").unwrap().unwrap().updated_at,
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    assert_eq!(r.view("main").probes_today, 0);
    pool.affinity_ttl_seconds = 3_600;
    r.h.store
        .update_pool(
            &pool,
            r.h.store.pool("main").unwrap().unwrap().updated_at,
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    // The router's purge drops a pin idle past the short TTL, and a probe renews only a pin that stands, so the
    // router places the session's pin again as its next request would.
    r.pin("main", "claude-sonnet-4-5", "a").await;
    r.step().await;
    assert_eq!(r.view("main").probes_today, 1);
    // The longest TTL a pool can hold outlives every due time, as the router's pin reads it.
    pool.affinity_ttl_seconds = u64::MAX;
    r.h.store
        .update_pool(
            &pool,
            r.h.store.pool("main").unwrap().unwrap().updated_at,
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (2, Reason::Scheduled),
        "the longest TTL probes"
    );
    // Turning the pool's toggle off holds too, and the recipe survives for the toggle coming back.
    pool.keepalive_json = serde_json::to_string(&KeepalivePolicy {
        enabled: false,
        ..RigSpec::default().policy
    })
    .unwrap();
    r.h.store
        .update_pool(
            &pool,
            r.h.store.pool("main").unwrap().unwrap().updated_at,
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (2, Reason::KeepaliveOff)
    );
}

/// The pin a probe follows has to outlive the probe's due time, the recipe's own TTL less the lead: half an hour of
/// pin carries a five-minute recipe's probe but not a one-hour recipe's, due 54 minutes after its request.
#[tokio::test]
async fn a_one_hour_recipe_holds_under_affinity_too_short_on_a_thirty_minute_pin_while_a_five_minute_one_probes(
) {
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.affinity_ttl_seconds = 1_800;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.event(json!({"event": "agent_start", "agent_id": "sub"}))
        .await
        .unwrap();
    let hour = BODY.replace(
        r#""cache_control":{"type":"ephemeral"}"#,
        r#""cache_control":{"type":"ephemeral","ttl":"1h"}"#,
    );
    r.up.push_credential_rule(
        A,
        "/v1/messages",
        fake_upstream::Respond::Json {
            status: 200,
            headers: vec![],
            body: br#"{"id":"m","type":"message","content":[],"usage":{"input_tokens":10,"cache_creation_input_tokens":2000,"cache_creation":{"ephemeral_5m_input_tokens":0,"ephemeral_1h_input_tokens":2000},"output_tokens":10}}"#.to_vec(),
        },
    );
    r.observe_with("main", &hour).await;
    assert_eq!(r.view("main").ttl_seconds, 3_600);
    r.observe("sub").await;
    assert_eq!(r.view("sub").ttl_seconds, 300);
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("sub").probes_today, r.view("sub").cause),
        (1, Reason::Scheduled),
        "the five-minute probe is due 270 s in, inside the pin"
    );
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::AffinityTooShort),
        "the hour recipe's probe is due 3,240 s in, past the pin"
    );
    // A pin as long as the hour recipe's due time carries its probe.
    pool.affinity_ttl_seconds = 3_240;
    r.h.store
        .update_pool(
            &pool,
            r.h.store.pool("main").unwrap().unwrap().updated_at,
            "test",
        )
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(3_240_000 - 270_000);
    r.step().await;
    assert_eq!(r.view("main").probes_today, 1);
}

#[tokio::test]
async fn opting_the_key_out_discards_an_armed_recipe_without_another_request() {
    let mut r = armed(RigSpec::default()).await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.view("main").probes_today,
        1,
        "one probe, so the recipe has an unanswered probe to settle"
    );
    let mut key = r.h.store.api_key("desktop").unwrap().unwrap();
    key.companion_permissions.keepalive = false;
    r.h.store
        .update_api_key(&key, key.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    let sent = r.up.requests().len();
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        r.up.requests().len(),
        sent,
        "no probe went upstream after the opt-out"
    );
    assert_eq!(
        (
            r.view("main").cause,
            r.view("main").next_probe_at,
            r.engine.stats().warming.retained_bytes
        ),
        (Reason::KeyOptedOut, None, 0),
        "the recipe is gone"
    );
    assert!(recipe_agents(&r.engine, "desktop", "session").is_empty());
    r.engine.flush_persisted().await;
    let rows = wait_for(std::time::Duration::from_secs(5), || {
        let rows =
            r.db.read_blocking(|c| {
                phoebis_ledger::read_rollups(c, 0, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        rows.iter()
            .any(|row| row.wasted_probes == 1)
            .then_some(rows)
    })
    .await;
    assert_eq!(
        rows.iter()
            .find(|row| row.wasted_probes == 1)
            .unwrap()
            .wasted_probe_reasons
            .get("released")
            .copied(),
        Some(1)
    );
}

#[tokio::test]
async fn two_agents_of_one_session_pinned_to_two_accounts_each_probe_their_own_account() {
    let mut r = rig(RigSpec {
        accounts: vec![api_key("a", A, 0), api_key("b", B, 0)],
        pool: PoolSpec {
            strategy: phoebis_store::Strategy::RoundRobin,
            ..PoolSpec::default()
        },
        ..RigSpec::default()
    })
    .await;
    // This test is about the per-agent gate, so it pins the placement it depends on: both agents observe the same
    // fixture body, and cohort placement would land them on one account through the shared static boundary.
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.affinity.subagent_placement = phoebis_store::SubagentPlacement::ByStrategy;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.observe("main").await;
    r.event(json!({"event": "agent_start", "agent_id": "worker"}))
        .await
        .unwrap();
    // Round robin lands the session's second fresh placement on the pool's other account, so main and its
    // subagent hold two pins on two accounts rather than sharing one.
    r.observe("worker").await;
    let main_account = r.view("main").account_id.clone().unwrap();
    let worker_account = r.view("worker").account_id.clone().unwrap();
    assert_ne!(main_account, worker_account);
    let credential_of = |account: &str| if account == "a" { A } else { B };

    r.advance(270_000);
    r.step().await;
    let probe_credentials: Vec<Option<String>> =
        r.up.requests()
            .into_iter()
            .filter(|q| q.body.windows(14).any(|w| w == b"\"max_tokens\":0"))
            .map(|q| q.credential().map(str::to_string))
            .collect();
    assert_eq!(probe_credentials.len(), 2, "both agents' recipes are due");
    assert!(
        probe_credentials.contains(&Some(credential_of(&main_account).to_string())),
        "the gate reads main's own pin"
    );
    assert!(
        probe_credentials.contains(&Some(credential_of(&worker_account).to_string())),
        "the gate reads the subagent's own pin"
    );

    // A cooldown on the subagent's account holds its recipe alone.
    let until = r.now() + 600_000;
    r.h.router
        .report(Report::Cooldown {
            account_id: worker_account.clone(),
            row: CooldownRow {
                account_id: worker_account.clone(),
                scope: CooldownScope::Account,
                until,
                set_at: r.now(),
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            lifecycle_generation: 1,
            credential_generation: 1,
            incarnation: 1,
        })
        .await;
    settled(&r, |r| {
        let worker_account = worker_account.clone();
        async move {
            r.h.router
                .cooldowns()
                .await
                .unwrap()
                .iter()
                .any(|c| c.account_id == worker_account)
        }
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("worker").probes_today, r.view("worker").cause),
        (1, Reason::Cooled),
        "the subagent's own account is cooled, so its recipe alone holds"
    );
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (2, Reason::Scheduled),
        "the main agent's own account is untouched by its sibling's cooldown"
    );
}

#[tokio::test]
async fn a_pin_the_router_moved_on_the_agents_own_request_holds_the_next_probe_under_pin_moved() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0), api_key("b", B, 0)],
        ..RigSpec::default()
    })
    .await;
    let first = r.view("main").account_id.clone().unwrap();
    let other_id = if first == "a" { "b" } else { "a" };
    let pin =
        r.h.router
            .pins()
            .await
            .unwrap()
            .into_iter()
            .find(|p| p.session_id == "session" && p.agent_id == "main")
            .expect("the first observed request left a pin");
    r.h.router
        .report(Report::Cooldown {
            account_id: first.clone(),
            row: CooldownRow {
                account_id: first.clone(),
                scope: CooldownScope::Account,
                until: r.now() + 600_000,
                set_at: r.now(),
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: Some(PinRef {
                key_id: pin.key_id.clone(),
                session_id: pin.session_id.clone(),
                agent_id: pin.agent_id.clone(),
                model: pin.model.clone(),
                epoch: pin.epoch,
                lane: pin.lane.clone(),
                entrypoint: None,
                effort: None,
                stamp: None,
            }),
            lifecycle_generation: 1,
            credential_generation: 1,
            incarnation: 1,
        })
        .await;
    settled(&r, |r| {
        let first = first.clone();
        async move {
            r.h.router
                .cooldowns()
                .await
                .unwrap()
                .iter()
                .any(|c| c.account_id == first)
        }
    })
    .await;
    // A direct select the engine never observes, so the recipe below still names the account the pin left.
    let snapshot = r.h.router.snapshot();
    let key = snapshot.key(&pin.key_id).unwrap();
    let answer =
        r.h.router
            .select(SelectRequest {
                request_id: "r-1".into(),
                attempt: 1,
                seq: 1,
                key_id: pin.key_id.clone(),
                key_generation: key.created_at,
                agent_id: pin.agent_id.clone(),
                session_id: pin.session_id.clone(),
                canonical_model: pin.model.clone(),
                folded_model: pin.model.clone(),
                candidates: resolve(&snapshot, key, &pin.model, &pin.model).unwrap(),
                portability: Portability::Portable,
                bind_cause: None,
                credit_account: None,
                attempted: vec![],
                now: r.now(),
                received_at: r.now(),
                fallback_ms: 60_000,
                revision: snapshot.revision,
                probe: None,
                count: false,
                request_class: None,
                context_compacted: false,
                boundaries: Arc::from([]),
                client: ClientClass::ClaudeCode,
                entrypoint: None,
                static_boundaries: Arc::from([]),
                marker: false,
                parent_agent_id: None,
                failed_over: None,
                pin_ended: false,
                keepalive_stopped: false,
                holds: Vec::new(),
                dialed: false,
                held_out: false,
                lane: lane_key(&pin.model, "standard", "none", "-"),
                fast: false,
                classifier: false,
                body_tokens: 0,
                effort: None,
            })
            .await
            .unwrap();
    assert!(
        matches!(&answer.result, SelectResult::Selected(selection) if selection.account.id == other_id),
        "the router places the freed session on the other account"
    );
    assert_eq!(
        r.view("main").account_id.as_deref(),
        Some(first.as_str()),
        "the recipe still names the account that answered it"
    );
    r.h.router
        .clear_cooldown(&first, CooldownScope::Account)
        .await
        .unwrap();
    r.advance(270_000);
    r.step().await;
    let probes: Vec<_> =
        r.up.requests()
            .into_iter()
            .filter(|q| q.body.windows(14).any(|w| w == b"\"max_tokens\":0"))
            .collect();
    assert!(
        probes.is_empty(),
        "no probe writes the prompt cold on {other_id}, where the pin moved"
    );
    assert_eq!(
        (r.view("main").account_id.as_deref(), r.view("main").cause),
        (Some(first.as_str()), Reason::PinMoved),
        "the recipe keeps its holder and holds while the pin stands on {other_id}"
    );
}

#[tokio::test]
async fn a_first_request_still_waiting_for_its_selection_reads_retained_under_awaiting_selection_behind_a_tick(
) {
    let mut r = rig(RigSpec::default()).await;
    r.engine.observe(r.observed("first", "main", BODY));
    r.step().await;
    let line = r.view("main");
    assert_eq!(
        (line.state, line.cause),
        (RecipeState::Retained, Reason::AwaitingSelection),
        "no pin has moved and no cache entry stands while the request waits for an account: {line:?}"
    );
}

#[tokio::test]
async fn the_due_time_follows_the_timings_lead_and_jitter() {
    let timing = KeepaliveTiming {
        lead_5m_ms: 90_000,
        jitter_5m_ms: 10_000,
        lead_1h_ms: 600_000,
        jitter_1h_ms: 0,
        ..KeepaliveTiming::default()
    };
    let mut r = armed(RigSpec {
        timing,
        ..RigSpec::default()
    })
    .await;
    let start = r.now();
    let due = r.view("main").next_probe_at.unwrap();
    assert!(
        (start + 200_000..=start + 210_000).contains(&due),
        "cache start plus 210 s less at most 10 s of jitter: {}",
        due - start
    );
    r.advance(199_000);
    r.step().await;
    assert_eq!(r.view("main").probes_today, 0, "not yet due");
    r.advance(11_000);
    r.step().await;
    assert_eq!(r.view("main").probes_today, 1);
    // A one-hour entry takes the one-hour lead.
    let r = rig(RigSpec {
        timing,
        ..RigSpec::default()
    })
    .await;
    let body = BODY.replace(
        r#""cache_control":{"type":"ephemeral"}"#,
        r#""cache_control":{"type":"ephemeral","ttl":"1h"}"#,
    );
    r.engine.observe(r.observed("req", "main", &body));
    r.engine.observe(r.selected("req", "a"));
    r.engine.observe(r.complete(
        "req",
        phoebis_bus::Outcome::Succeeded,
        Some(phoebis_bus::Usage {
            cache_write_1h_tokens: Some(2_000),
            ..Default::default()
        }),
    ));
    assert_eq!(
        r.view("main").next_probe_at,
        Some(r.now() + 3_600_000 - 600_000)
    );
}

#[tokio::test]
async fn the_session_expiry_discards_recipes_and_the_scheduler_ticks() {
    // The expiry ends the session long before the idle window would.
    let mut r = armed(RigSpec {
        session_expiry: std::time::Duration::from_secs(600),
        ..RigSpec::default()
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(r.view("main").probes_today, 1);
    r.advance(330_000);
    r.step().await;
    assert!(
        r.engine.sessions().is_empty(),
        "600 s past the last real request the session is gone"
    );
    assert_eq!(r.engine.stats().warming.retained_bytes, 0);
    assert_eq!(r.engine.stats().sessions.entries, 0);
    let r = rig(RigSpec::default()).await;
    let scheduler = r.engine.spawn_scheduler();
    r.engine.shutdown().await;
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(2), scheduler)
            .await
            .is_ok(),
        "the ticker stops on shutdown"
    );
}

/// The skipped-probe total the ledger writer has landed, once it has reached `want`, behind a save that releases the
/// skips a hold queued.
async fn skipped(r: &Rig, want: u64) -> u64 {
    r.engine.flush_persisted().await;
    wait_for(std::time::Duration::from_secs(5), || {
        let rows =
            r.db.read_blocking(|c| {
                read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        let total: u64 = rows.iter().map(|row| row.probes_skipped).sum();
        (total >= want).then_some(total)
    })
    .await
}

/// A hold is a transition, not a state the ticker re-counts: a five-hour cooldown withholds one probe, not
/// one per second of it, and the reason behind it is counted once per hold rather than once per tick.
#[tokio::test]
async fn a_hold_counts_one_skipped_probe_however_many_ticks_it_spans() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    let until = r.now() + 600_000;
    r.h.router
        .report(Report::Cooldown {
            account_id: "a".into(),
            row: CooldownRow {
                account_id: "a".into(),
                scope: CooldownScope::Account,
                until,
                set_at: r.now(),
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            lifecycle_generation: 1,
            credential_generation: 1,
            incarnation: 1,
        })
        .await;
    settled(&r, |r| async move {
        r.h.router
            .cooldowns()
            .await
            .unwrap()
            .iter()
            .any(|c| c.account_id == "a")
    })
    .await;
    r.advance(270_000);
    for _ in 0..10 {
        r.step().await;
    }
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Cooled)
    );
    assert_eq!(
        r.engine.reasons().get(&Reason::Cooled).copied(),
        Some(1),
        "ten ticks of one hold"
    );
    assert_eq!(skipped(&r, 1).await, 1, "one withheld probe, not ten");
    // A hold whose reason changes is a new hold: the account comes out of the cooldown disabled.
    r.h.router
        .clear_cooldown("a", CooldownScope::Account)
        .await
        .unwrap();
    r.h.store.set_enabled("a", false, "test").unwrap();
    r.h.router.reload().await.unwrap();
    for _ in 0..5 {
        r.step().await;
    }
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Paused)
    );
    assert_eq!(
        (
            r.engine.reasons().get(&Reason::Cooled).copied(),
            r.engine.reasons().get(&Reason::Paused).copied()
        ),
        (Some(1), Some(1)),
        "once per reason"
    );
    assert_eq!(skipped(&r, 2).await, 2, "one withheld probe per hold");
}

/// A request the guard sets aside never touches `reason`, so it must not read as the hold beginning again: an
/// overage hold that spans an auxiliary request still withholds exactly the one probe it always did.
#[tokio::test]
async fn an_auxiliary_request_mid_hold_leaves_the_skipped_count_at_one() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.enter_overage("a", r.now() + 600_000).await;
    settled(&r, |r| async move {
        r.h.router
            .overage("a")
            .await
            .unwrap()
            .is_some_and(|e| e.in_use)
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Overage)
    );
    r.engine.observe(r.observed_with(
        "aux",
        "main",
        Some("auxiliary"),
        None,
        &[],
        BODY.as_bytes(),
        "claude-sonnet-4-5",
    ));
    assert_eq!(
        r.view("main").cause,
        Reason::Overage,
        "the auxiliary request left the hold's own reason alone"
    );
    for _ in 0..5 {
        r.step().await;
    }
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Overage)
    );
    assert_eq!(
        skipped(&r, 1).await,
        1,
        "one withheld probe, not one per auxiliary request the hold spanned"
    );
}

/// A pause clears the schedule, so a recipe paused by a 429 is not armed; the retention rules still have to
/// reach it, or an opt-out could never discard it and the idle limit could never settle it while the
/// companion keeps reporting.
#[tokio::test]
async fn the_retention_rules_reach_a_paused_recipe() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.up.push_credential_rule(
        A,
        "/v1/messages",
        relay_common::json_429_unified(4_600, "five_hour"),
    );
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").cause, r.view("main").next_probe_at),
        (Reason::ProbeRetryLimit, None),
        "the 429's first rung would land at the entry's expiry, so the ladder paused the recipe and cleared its \
         schedule"
    );
    assert!(!recipe_agents(&r.engine, "desktop", "session").is_empty());
    // A paused line reads so whether or not its prompt is kept, and main holds the rig's one recipe.
    assert!(
        r.engine.stats().warming.retained_bytes > 0,
        "the pause keeps the prompt for the opt-out to discard"
    );
    let mut key = r.h.store.api_key("desktop").unwrap().unwrap();
    key.companion_permissions.keepalive = false;
    r.h.store
        .update_api_key(&key, key.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.step().await;
    assert_eq!(
        (
            r.view("main").cause,
            r.engine.stats().warming.retained_bytes
        ),
        (Reason::KeyOptedOut, 0),
        "the opt-out discarded the paused recipe"
    );
    // The idle limit settles one too, once the companion has gone silent for longer than the limit.
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.advance(270_000);
    assert!(
        r.now() - NOW > LEASE_MS,
        "the first step outlasts the session's lease"
    );
    r.step().await;
    assert_eq!(
        r.view("main").probes_today,
        1,
        "one probe to settle as wasted"
    );
    r.up.push_credential_rule(
        A,
        "/v1/messages",
        relay_common::json_429_unified(4_600, "five_hour"),
    );
    r.advance(270_000);
    r.step().await;
    assert_eq!(r.view("main").next_probe_at, None, "paused by the 429");
    r.advance(3_600_000);
    r.step().await;
    // No settlement waits for a save yet, so this save sends nothing to the ledger ahead of the lapse below.
    let saved = r.saved("main").await;
    let unanswered = saved["unanswered"].as_array().map_or(0, Vec::len)
        + saved["kept"].as_array().map_or(0, Vec::len);
    assert_eq!(
        (
            r.view("main").cause,
            r.engine.stats().warming.retained_bytes,
            unanswered
        ),
        (Reason::IdleLimit, 0, 1),
        "the ceiling keeps the probe pending"
    );
    // The probe's entry ended long before the ceiling, so the next tick's lapse settles it, and the save that drops
    // the probe, which the production flusher runs on its own, sends the settlement to the ledger.
    r.advance(1_000);
    r.step().await;
    r.engine.flush_persisted().await;
    let rows = wait_for(std::time::Duration::from_secs(5), || {
        let rows =
            r.db.read_blocking(|c| {
                read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
            })
            .unwrap();
        rows.iter()
            .any(|row| row.wasted_probes == 1)
            .then_some(rows)
    })
    .await;
    assert_eq!(
        rows.iter()
            .find(|row| row.wasted_probes == 1)
            .unwrap()
            .wasted_probe_reasons
            .get("idle_limit")
            .copied(),
        Some(1)
    );
}

/// Whether the router's pin of the rig's agent `agent` carries the keepalive's stop. A tick hands its stops to the
/// router's mailbox ahead of its return, so the ask behind it reads them applied.
async fn stopped(r: &Rig, agent: &str) -> bool {
    r.h.router
        .pins()
        .await
        .unwrap()
        .into_iter()
        .find(|pin| pin.agent_id == agent)
        .unwrap_or_else(|| panic!("no pin of {agent}"))
        .keepalive_stopped
}

/// Ticks at every due probe and at `at` itself, the clock moved in steps an attending mod's heartbeat renews the lease
/// inside, so each probe lands when due and the last tick lands on `at`.
async fn tick_to(r: &mut Rig, at: i64) {
    loop {
        let now = r.now();
        let due = r
            .engine
            .sessions()
            .iter()
            .filter_map(|s| s.keepalive.next_probe_at)
            .filter(|due| *due > now)
            .min();
        let next = due.map_or(at, |due| due.min(at)).max(now);
        r.advance_attended(next - now).await;
        r.step().await;
        if next >= at {
            return;
        }
    }
}

/// When the entry that the agent's last probe kept expires: a lead past the next probe's due time, the rig's timing
/// holding no jitter.
fn entry_expiry(r: &Rig, agent: &str) -> i64 {
    r.view(agent).next_probe_at.expect("a probe is due") + 30_000
}

/// The policy that the rig's pool runs, enabled, with `edit` applied.
fn policy(edit: impl FnOnce(&mut KeepalivePolicy)) -> KeepalivePolicy {
    let mut policy = KeepalivePolicy {
        enabled: true,
        ..KeepalivePolicy::default()
    };
    edit(&mut policy);
    policy
}

#[tokio::test]
async fn an_attended_main_past_its_idle_limit_leaves_its_pin_stopped_at_its_entrys_expiry() {
    let mut r = rig(RigSpec {
        policy: policy(|p| p.max_idle_seconds = 1_800),
        ..RigSpec::default()
    })
    .await;
    r.observe("main").await;
    let start = r.now();
    r.state("main", "idle").await;
    tick_to(&mut r, start + 1_800_000 - 1).await;
    let expires = entry_expiry(&r, "main");
    tick_to(&mut r, start + 1_800_000).await;
    assert_eq!(r.view("main").cause, Reason::IdleLimit);
    tick_to(&mut r, expires).await;
    assert!(stopped(&r, "main").await);
}

/// A subagent's park on a background command ends at its deadline, where no rule says probe for a subagent.
#[tokio::test]
async fn a_parked_subagent_past_its_parked_limit_leaves_its_pin_stopped_at_its_entrys_expiry() {
    let mut r = rig(RigSpec::default()).await;
    r.event(json!({"event": "agent_start", "agent_id": "worker"}))
        .await
        .unwrap();
    r.observe("worker").await;
    let start = r.now();
    r.report(json!({
        "event": "state",
        "agent_id": "worker",
        "state": "parked",
        "park_kind": "background",
        "deadline": start + 20 * MINUTE,
    }))
    .await
    .unwrap();
    tick_to(&mut r, start + 20 * MINUTE - 1).await;
    let expires = entry_expiry(&r, "worker");
    tick_to(&mut r, start + 20 * MINUTE).await;
    assert_eq!(r.view("worker").cause, Reason::ParkedLimit);
    tick_to(&mut r, expires).await;
    assert!(stopped(&r, "worker").await);
}

/// Main parked on a wake 40.5 minutes out under an idle window and a horizon of 20 minutes each, below the rig's
/// break-even: the window's end finds the wake past the horizon with the entry warm, and 30 seconds on the wake comes
/// inside it. Answers the rig, the instant of the request and the expiry of the entry that the hold finds.
async fn held_under_a_twenty_minute_horizon() -> (Rig, i64, i64) {
    let mut r = rig(RigSpec {
        policy: policy(|p| {
            p.max_idle_seconds = 1_200;
            p.scheduled_horizon_seconds = Some(1_200);
        }),
        ..RigSpec::default()
    })
    .await;
    r.observe("main").await;
    let start = r.now();
    r.report(json!({
        "event": "state",
        "agent_id": "main",
        "state": "parked",
        "park_kind": "scheduled",
        "wake_at": start + 40 * MINUTE + 30_000,
    }))
    .await
    .unwrap();
    tick_to(&mut r, start + 20 * MINUTE - 1).await;
    let expires = entry_expiry(&r, "main");
    tick_to(&mut r, start + 20 * MINUTE).await;
    assert_eq!(r.view("main").cause, Reason::Horizon);
    (r, start, expires)
}

#[tokio::test]
async fn a_horizon_hold_leaves_the_pin_stopped_until_the_wake_comes_inside_the_horizon() {
    let (mut r, start, _) = held_under_a_twenty_minute_horizon().await;
    assert!(stopped(&r, "main").await, "the hold stops the probes");
    tick_to(&mut r, start + 20 * MINUTE + 30_000).await;
    assert_eq!(
        (r.view("main").cause, stopped(&r, "main").await),
        (Reason::Scheduled, false),
        "the wake inside the horizon lifts the hold while the entry is warm"
    );
}

/// The pool disabled under the hold writes its own reason over `horizon`, and it is enabled again behind the instant at
/// which the wake comes inside the horizon, with the entry warm. The disabled pool's key reports nothing, so the tick
/// under it falls inside the lease of the last heartbeat.
#[tokio::test]
async fn a_horizon_stop_lifts_where_the_probes_go_on_behind_a_disabled_pool() {
    let (mut r, start, _) = held_under_a_twenty_minute_horizon().await;
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = false;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    r.advance(10_000);
    r.step().await;
    assert_eq!(r.view("main").cause, Reason::PoolDisabled);
    let mut pool = r.h.store.pool("main").unwrap().unwrap();
    pool.enabled = true;
    r.h.store
        .update_pool(&pool, pool.updated_at, "test")
        .unwrap();
    r.h.router.reload().await.unwrap();
    tick_to(&mut r, start + 20 * MINUTE + 30_000).await;
    assert_eq!(
        (r.view("main").cause, stopped(&r, "main").await),
        (Reason::Scheduled, false),
        "the probes go on, and the stop ends with the hold"
    );
}

/// No tick runs between the hold's start and an instant past both the entry's expiry and the wake's return inside the
/// horizon, as behind a stall of the process.
#[tokio::test]
async fn a_hold_whose_entry_expired_before_the_wake_came_inside_the_horizon_leaves_the_pin_stopped()
{
    let (mut r, start, expires) = held_under_a_twenty_minute_horizon().await;
    let now = r.now();
    r.advance_attended(expires.max(start + 20 * MINUTE + 30_000) + 1_000 - now)
        .await;
    r.step().await;
    assert_eq!(
        (r.view("main").cause, stopped(&r, "main").await),
        (Reason::Expired, true)
    );
}

/// The staging of `the_retention_rules_reach_a_paused_recipe`: the 429 pauses the recipe at its first probe, and the
/// silent session's idle limit takes it with its entry long expired.
#[tokio::test]
async fn a_paused_main_past_its_idle_limit_leaves_its_pin_unstopped() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.up.push_credential_rule(
        A,
        "/v1/messages",
        relay_common::json_429_unified(4_600, "five_hour"),
    );
    r.advance(270_000);
    r.step().await;
    assert_eq!(r.view("main").cause, Reason::ProbeRetryLimit);
    r.advance(3_600_000);
    r.step().await;
    assert_eq!(
        (r.view("main").cause, stopped(&r, "main").await),
        (Reason::IdleLimit, false)
    );
}

/// A five-hour cooldown on the rig's one account, applied and settled.
async fn cool_account(r: &Rig) {
    r.h.router
        .report(Report::Cooldown {
            account_id: "a".into(),
            row: CooldownRow {
                account_id: "a".into(),
                scope: CooldownScope::Account,
                until: r.now() + 600_000,
                set_at: r.now(),
                reason: "rate_limit".into(),
                window: "five_hour".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            lifecycle_generation: 1,
            credential_generation: 1,
            incarnation: 1,
        })
        .await;
    settled(r, |r| async move {
        r.h.router
            .cooldowns()
            .await
            .unwrap()
            .iter()
            .any(|c| c.account_id == "a")
    })
    .await;
}

/// A hold that begins before its probe is due withholds nothing yet: the skip is counted once the due time
/// passes, whichever tick the hold started on.
#[tokio::test]
async fn a_hold_counts_its_skip_when_the_held_probe_comes_due() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    // The account is cooled ten seconds in, with the probe due at 270 s.
    r.advance(10_000);
    cool_account(&r).await;
    for _ in 0..3 {
        r.step().await;
    }
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Cooled)
    );
    r.engine.flush_persisted().await;
    // Drained rather than polled: what this half asserts is that no skipped row lands at all.
    r.ledger.clone().shutdown().await.unwrap();
    let rows =
        r.db.read_blocking(|c| {
            read_rollups(c, hour_of(NOW) - 3_600, i64::MAX, &RollupSelect::default())
        })
        .unwrap();
    assert_eq!(
        rows.iter().map(|row| row.probes_skipped).sum::<u64>(),
        0,
        "no probe was due while the hold began"
    );
    // The same hold once the due time has passed: one withheld probe, however many ticks follow it.
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    r.advance(10_000);
    cool_account(&r).await;
    for _ in 0..3 {
        r.step().await;
    }
    r.advance(270_000);
    for _ in 0..5 {
        r.step().await;
    }
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Cooled)
    );
    assert_eq!(
        skipped(&r, 1).await,
        1,
        "one withheld probe, counted when it came due"
    );
}

/// The id `catalog_rules` resolves the rig's `claude-sonnet-4-5` spelling to.
const DATED: &str = "claude-sonnet-4-5-20250929";

#[tokio::test]
async fn a_recipe_retained_before_its_model_resolved_is_held_by_a_cooldown_under_the_dated_id() {
    let mut r = armed(RigSpec {
        accounts: vec![api_key("a", A, 0)],
        ..RigSpec::default()
    })
    .await;
    assert_eq!(r.view("main").model, "claude-sonnet-4-5");
    // The refresh lands the dated id; the relay names requests by it only once the router has moved the
    // spelling's pins and cooldowns.
    let listing = relay_common::catalog_rules().remove(0);
    r.h.catalog_up
        .push_credential_rule(A, &listing.path_prefix, listing.respond);
    let a = r.h.store.account("a").unwrap().unwrap();
    r.h.catalog.refresh(&a).await;
    assert_eq!(
        r.h.catalog.lookup("claude-sonnet-4-5").as_deref(),
        Some(DATED)
    );
    r.h.router
        .report(Report::Cooldown {
            account_id: "a".into(),
            row: CooldownRow {
                account_id: "a".into(),
                scope: CooldownScope::Model(DATED.into()),
                until: r.now() + 600_000,
                set_at: r.now(),
                reason: phoebis_routing::MODEL_REJECTED_REASON.into(),
                window: "model_rejection".into(),
                source_request_id: None,
                incarnation: 1,
                spend_share: None,
            },
            refused_share: None,
            pin: None,
            lifecycle_generation: 1,
            credential_generation: 1,
            incarnation: 1,
        })
        .await;
    settled(&r, |r| async move {
        r.h.router
            .cooldowns()
            .await
            .unwrap()
            .iter()
            .any(|c| c.scope == CooldownScope::Model(DATED.into()))
    })
    .await;
    r.advance(270_000);
    r.step().await;
    assert_eq!(
        (r.view("main").probes_today, r.view("main").cause),
        (0, Reason::Cooled),
        "the gate reads the cooldown under the name the router holds, so no probe is dispatched"
    );
    assert_eq!(r.view("main").model, DATED);
}
