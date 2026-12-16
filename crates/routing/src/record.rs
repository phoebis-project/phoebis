//! Record v3: the exact log of one routing decision, what the engine read in the order it read it and what it
//! wrote. It travels beside the attempt's `SelectionTrace`, which the analytics keep reading. Nothing a rollup
//! reads lives here alone. A word from a fixed vocabulary is a `&'static str`, an entity is its id, and a field
//! the decision did not reach serializes as `null`.

use std::collections::BTreeMap;

use phoebis_store::PoolRow;

use crate::select::{
    lane_parts, ClientClass, CohortHold, HoldFacts, HoldReason, Placement, SelectRequest,
};
use crate::state::Tier;
use crate::RegistrySnapshot;

pub const RECORD_VERSION: u32 = 3;

/// Every step id the engine records with the verdict words it writes, in the ids' order, the two steps the refusal
/// record writes by hand (`admission`, `selection`) and the fit table it appends whole (`fit`) included. The
/// recorder asserts each of its calls against this list, and the console's station table is held to it through the
/// fixture `tests/walk_steps.rs` writes.
pub const WALK_STEPS: &[(&str, &[&str])] = &[
    ("admission", &["refused"]),
    ("bound", &["exhausted", "passed", "renewed"]),
    ("cap_filter", &["dropped", "passed"]),
    ("eligible", &["match", "none"]),
    ("exhausted", &["exhausted"]),
    ("fit", &["fits", "least_bad", "none", "rewrite_only"]),
    ("hold", &["held", "placed"]),
    ("move:drain", &["fired", "no", "not_run"]),
    ("move:overage", &["fired", "no", "not_run"]),
    ("move:return_to_plan", &["fired", "no", "not_run"]),
    ("move:shed", &["fired", "no", "not_run"]),
    ("move:spent", &["fired", "held", "no", "not_run"]),
    ("partitions", &["match", "none"]),
    ("pick", &["chosen", "none"]),
    ("pin", &["match", "none"]),
    ("probe", &["answered", "passed"]),
    ("renew", &["renewed"]),
    ("reserve", &["booked", "none"]),
    ("rung:content", &["match", "none"]),
    ("rung:static", &["match", "none", "not_run"]),
    ("rung:with_main", &["match", "none", "not_run"]),
    ("selection", &["not_run"]),
];

/// The words a partition fact carries in place of a count: `off` for a partition the pool's settings switched off,
/// `held` when every member sat at its in-flight cap, `fell_through` when a preference would have emptied a non-empty
/// set. The console tones each as a verdict word on the partition's station.
pub const PARTITION_VALUES: &[&str] = &["fell_through", "held", "off"];

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DecisionRecord {
    pub version: u32,
    pub request: RequestFacts,
    /// `None` for a request that pins nothing, with `pin_reason` beside it.
    pub pin: Option<PinFacts>,
    /// `not_looked_up` (made before the pin lookup whatever session the request named: a refusal's, or the engine's
    /// when the snapshot holds no pool for the request's key), `pinning_off`, or `classifier` for the client's
    /// classifier call, which runs without a pin, and `None` beside a pin block.
    pub pin_reason: Option<&'static str>,
    /// `None` for a refusal whose key or pool the snapshot no longer holds (a revoked key's), written as `null`.
    pub settings: Option<Settings>,
    pub candidates: Vec<CandidateFacts>,
    pub walk: Vec<WalkStep>,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RequestFacts {
    pub request_id: String,
    pub attempt: u32,
    pub seq: u32,
    pub at: i64,
    /// When the relay received the request, which every selection of it carries unchanged. A refusal carries its
    /// `at`, since it refuses before any selection.
    pub received_at: i64,
    pub key_id: String,
    pub key_generation: i64,
    pub pool_id: String,
    /// The client's own session id, which the pin and the pin events are keyed on. `None` on a refusal of a
    /// request without the session header, which names none.
    pub session_id: Option<String>,
    pub agent_id: String,
    pub parent_agent_id: Option<String>,
    pub client_class: &'static str,
    pub request_class: Option<String>,
    pub canonical_model: String,
    pub lane: LaneFacts,
    pub flags: RequestFlags,
    pub chain: ChainFacts,
    pub attempted: Vec<String>,
    pub holds: Vec<HoldFacts>,
    pub registry_revision: u64,
    /// The relay's estimate of the body's prompt tokens, which a fresh session's rewrite and booking read: `Some` on
    /// every selection the engine ran, `None` on a refusal, whose request carries no estimate.
    pub body_tokens: Option<u64>,
}

impl RequestFacts {
    /// The request block as a refusal records it: `received_at` at the request's `at` and no body estimate.
    pub(crate) fn of(
        request: RefusedRequest,
        pool_id: String,
        registry_revision: u64,
    ) -> RequestFacts {
        RequestFacts {
            request_id: request.request_id,
            attempt: request.attempt,
            seq: request.seq,
            at: request.at,
            received_at: request.at,
            key_id: request.key_id,
            key_generation: request.key_generation,
            pool_id,
            session_id: request.session_id,
            agent_id: request.agent_id,
            parent_agent_id: request.parent_agent_id,
            client_class: request.client.as_str(),
            request_class: request.request_class,
            canonical_model: request.canonical_model,
            lane: request.lane,
            flags: request.flags,
            chain: request.chain,
            attempted: request.attempted,
            holds: request.holds,
            registry_revision,
            body_tokens: None,
        }
    }
}

/// The request's cache lane split from its `lane_key` spelling.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct LaneFacts {
    pub speed: String,
    pub thinking: String,
    pub effort: String,
}

impl LaneFacts {
    /// `lane_key` spells the lane `<model>|<speed>|<thinking>|<effort>`: the last three parts are the lane's own.
    pub(crate) fn of(lane: &str) -> LaneFacts {
        let [effort, thinking, speed, _] = lane_parts(lane).map(|part| part.unwrap_or_default());
        LaneFacts {
            speed: speed.to_string(),
            thinking: thinking.to_string(),
            effort: effort.to_string(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct RequestFlags {
    pub fast: bool,
    pub count: bool,
    pub probe: bool,
    pub portable: bool,
    pub marker: bool,
    pub context_compacted: bool,
}

impl RequestFlags {
    pub(crate) fn of(request: &SelectRequest) -> RequestFlags {
        RequestFlags {
            fast: request.fast,
            count: request.count,
            probe: request.probe.is_some(),
            portable: request.portability.is_portable(),
            marker: request.marker,
            context_compacted: request.context_compacted,
        }
    }
}

/// The chains' counts, never the hashes: the record keeps a matched boundary's hash in the prefix lookups alone.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct ChainFacts {
    pub static_boundaries: u32,
    pub boundaries: u32,
    pub static_hash: bool,
}

impl ChainFacts {
    pub(crate) fn of(request: &SelectRequest) -> ChainFacts {
        ChainFacts {
            static_boundaries: u32::try_from(request.static_boundaries.len()).unwrap_or(u32::MAX),
            boundaries: u32::try_from(request.boundaries.len()).unwrap_or(u32::MAX),
            static_hash: request.static_hash().is_some(),
        }
    }
}

/// Step 1's reading of the pin. `found` is `live`, `expired_idle`, `left_pool` or `none`. The row's fields are
/// `None` under `none`, and the warmth pair under anything but `live`.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PinFacts {
    pub found: &'static str,
    pub account_id: Option<String>,
    pub epoch: Option<u64>,
    pub incarnation: Option<u64>,
    pub created_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub last_refresh_at: Option<i64>,
    pub idle_ms: Option<i64>,
    pub refresh_age_ms: Option<i64>,
    pub lane: Option<String>,
    pub shed: Option<PinShed>,
    pub marked: bool,
    pub warmth: Option<&'static str>,
    pub warmth_cause: Option<&'static str>,
    pub released: Vec<&'static str>,
    /// The row's mark as step 1 read it, after the heal check: when it was made, the account it was made on and the
    /// window whose trigger made it, `None` on a row that carries none.
    pub marked_at: Option<i64>,
    pub marked_on: Option<String>,
    pub marked_window: Option<String>,
    /// The pin's cycle, the count-weighted mean of its last eight gaps between a dispatch and the next arrival, `None`
    /// until a gap under the pool's burn average has been measured.
    pub cycle_ms: Option<i64>,
    /// The end of the slow-down hold standing on the pin, `None` with none.
    pub slow_down_until: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PinShed {
    pub from: String,
    pub at: i64,
    /// Why the stamp was written: `round` for a shedding round's move, the failover's reason word (`cooldown`,
    /// `fast_lane`, `mark`) for a failover's landing, and `round` for a row stamped before the pin carried a reason.
    pub reason: String,
}

/// The values that entered the decision, each named by the `PoolRow` field it is read from, so a renamed setting
/// renames here with no second edit.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Settings {
    pub strategy: &'static str,
    pub prefer_subscription: bool,
    pub overage_policy: &'static str,
    pub affinity_ttl_seconds: u64,
    pub affinity_mode: &'static str,
    pub session_placement: &'static str,
    pub min_shared_prefix_tokens: u64,
    pub subagent_placement: &'static str,
    pub five_hour_ceiling: f64,
    pub weekly_ceiling: f64,
    pub load_shedding: bool,
    pub protect_fable_allowance: &'static str,
    pub migrate_when_spent: bool,
    pub overage_move_grace_minutes: u32,
    pub wind_down_minutes: u32,
    pub return_to_plan: &'static str,
    pub return_to_plan_dwell_seconds: u32,
    pub shed_cap: f64,
    pub burn_average_seconds: u64,
    pub shed_dwell_seconds: u64,
    pub warm_sessions: &'static str,
    pub slow_down: bool,
    pub slow_down_stretch_seconds: u32,
    pub slow_down_hold_seconds: u32,
    pub in_flight_cap: u32,
    pub retry_in_place_seconds: u64,
    pub pool_updated_at: i64,
}

/// One pool member's standing at decision time, eligible or not, in the candidate list's order.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct CandidateFacts {
    pub account_id: String,
    pub incarnation: u64,
    pub kind: &'static str,
    pub plan_tier: Option<String>,
    pub enabled: bool,
    pub state: &'static str,
    pub priority: u32,
    /// `choose`'s `key_of` computed for every member: group, priority, overage bit.
    pub tier: Tier,
    pub in_overage: bool,
    pub overage: Option<OverageFacts>,
    pub in_flight: u32,
    pub in_flight_cap: u32,
    /// By window name: the three plan windows for a subscription member (a usage-based seat holds none), the worst
    /// bucket and the two fast buckets for an api_key one, each as `predicted` reads it at decision time, and
    /// `spend` for a usage-based seat while its share is held: the share, the window's reset with its source, and no
    /// lead, projection or demand.
    pub windows: BTreeMap<&'static str, WindowFacts>,
    pub allowance_known: bool,
    /// Filled for every member under Pace, chosen or not, and `None` under another strategy.
    pub pace: Option<PaceFacts>,
    pub budget: Vec<BudgetFacts>,
    pub cooldowns: Vec<CooldownFacts>,
    pub credits: Option<CreditsFacts>,
    pub term: Option<TermFacts>,
    pub prefix: PrefixLookup,
    pub obstacle: Option<ObstacleFacts>,
    /// The line that closes the member to the request, as step 2 reads it for a request that reads the lines. `None`
    /// for a member at no line and for a request sent fast, a token count, a probe and a marked classifier call.
    pub closed: Option<ClosedFacts>,
    /// The partition that dropped the member: a label that `narrow` writes, or `spent`, which step 6 writes for a
    /// member that it drops and the bound fence for the account that it refused the request on. A line's partition and
    /// the fence at a refusing line write the line's word, `at_ceiling` or `fable_reserved`, or `spent` for an account
    /// that holds no allowance. `None` for one every partition kept.
    pub partition: Option<&'static str>,
    pub rank: Option<u32>,
    pub score: Option<f64>,
    /// `chosen`, `renewed`, `held_on`, `source`, `destination`, `eligible`, `ranked`, `out`, `not_needed`.
    pub verdict: &'static str,
    /// The runway on the window that `binding` names, filled where `fit` is: `None` for an unbounded one and on an
    /// `at_ceiling`, `ending`, `fable_reserved` or `spent` row, which states none. On a placement a `least_bad` row
    /// states the runway to 1.0.
    pub runway_ms: Option<i64>,
    /// The request's fit on the member, filled where a move's gate read it or, for a placement, where the `no_fit`
    /// partition or a line's partition read it: `at_ceiling`, `ending`, `fable_reserved`, `fits`, `least_bad`,
    /// `rewrite_only` or `spent`. On a placement, `spent` in place of `least_bad` or `ending` for a member that holds
    /// no allowance, which stands on the last rung and states no runway and no window. A line's partition writes the
    /// line's word for a member that it passes over, or `spent` where the member holds no allowance, with no runway and
    /// no window. A move's gate writes its own verdict.
    pub fit: Option<&'static str>,
    /// The window that binds `runway_ms`, `None` where none binds it, as on a `spent` row.
    pub binding: Option<String>,
    /// The burn of the pool's pins on the member: share per hour per plan window, the unit the record states as
    /// `percent_per_hour`. Empty for an api_key member and an untiered one, which price no burn.
    pub burn: BTreeMap<String, f64>,
    /// The member's slow-down factor from the entry the last pinned selection on it wrote, `None` with no entry or on a
    /// pool whose slow-down is off.
    pub factor: Option<f64>,
}

/// A line that closes a member: its word, the closing window that resets last with its reset (`None` where no closing
/// window names one), the instant of the close, and what the line read.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ClosedFacts {
    pub line: &'static str,
    pub window: &'static str,
    pub until: Option<i64>,
    /// When a selection first read the member at the line on `window`, this decision's instant where it was the first.
    /// The close holds the member closed while the window reads within two points under the line.
    pub since: i64,
    #[serde(flatten)]
    pub reading: ClosedReading,
}

/// What a line read: at the ceiling line, the prediction of the line's window and the pool's `weekly_ceiling`, and at
/// the Fable line, the 7-day room and the figure of the line that it read under.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum ClosedReading {
    Ceiling { prediction: f64, ceiling: f64 },
    Fable { room: f64, figure: f64 },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct OverageFacts {
    pub since: i64,
    pub reset: Option<i64>,
    pub source: &'static str,
    pub observed_at: i64,
}

/// `ahead` is how far the window's prediction runs ahead of its pace, the utilization less the share of the window
/// that has elapsed, for the two shared plan windows, and `None` elsewhere.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct WindowFacts {
    pub utilization: f64,
    pub reset: Option<i64>,
    pub source: &'static str,
    pub observed_at: i64,
    pub age_ms: i64,
    pub ahead: Option<f64>,
    /// The projection at the window's horizon and the horizon, filled for a plan window of a subscription member.
    pub projection: Option<f64>,
    pub horizon: Option<i64>,
    /// The demand on the 5-hour window of a subscription member, share per hour: the pins' burn over the account's
    /// speed, the bookings' undivided. `None` on every other window.
    pub demand: Option<f64>,
    /// The live reservations' rewrite on the window, summed: what `predicted` added to the reading.
    pub reserved: f64,
}

/// `end`, `deadline` and `hours` are `None` and `burn` is 0 for a paid source (an api_key member or a usage-based
/// seat), which Pace scores by its remaining share alone. A subscription member with neither a reset nor an end reads a
/// week of hours.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PaceFacts {
    pub remaining: f64,
    pub reset: Option<i64>,
    pub end: Option<i64>,
    pub deadline: Option<i64>,
    pub hours: Option<f64>,
    pub score: f64,
    /// The window the score read (`seven_day`, or the model's week such as `seven_day_fable`). `None` for a paid
    /// source, which no plan window scores. The caller holds the window, so the console derives nothing.
    pub window: Option<String>,
    /// The demand of the pins on the account on `window`, their burn over the account's realized speed, share per
    /// hour: the burn the score subtracted. Beside a Fable reservation it is the demand of the pins and bookings whose
    /// model draws no model week, since the reservation stands for the others.
    pub burn: f64,
    /// The share of the member's 7-day room the score held back for the Fable week. On a pool whose
    /// `protect_fable_allowance` is `steer` or `refuse` it is the whole Fable room, the figure of the Fable line, on an
    /// account open to the request, and the forecast of the account's Fable use until the deadline on one closed to
    /// it. A pool at `off` holds back the forecast on each account. Null where no reservation applies.
    pub fable_reservation: Option<f64>,
}

/// The spend and its period are the ledger's spend row for the budget's period, all `None` while the ledger has
/// reported none. The budget stays listed.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct BudgetFacts {
    pub period: &'static str,
    pub budget_usd: f64,
    pub spent_usd: Option<f64>,
    pub period_start: Option<i64>,
    pub period_end: Option<i64>,
    pub observed_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct CooldownFacts {
    pub scope: String,
    pub reason: String,
    pub window: String,
    pub until: i64,
    pub blocking: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct CreditsFacts {
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    pub utilization: Option<f64>,
    pub observed_at: i64,
    pub blocked: Option<String>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct TermFacts {
    pub since: Option<i64>,
    pub trial_ends_at: Option<i64>,
    pub canceled: bool,
    pub ends_at: Option<i64>,
    pub winding_down: bool,
    pub ended: bool,
}

/// Per rung, the member's deepest visited entry (`content`, `static_`) and, apart from it, the entry the rung
/// accepted on this member (`content_match`, `static_match`): the same entry when the deepest was accepted, a
/// shallower one when a deeper entry was refused, `None` when the rung accepted none of the member's or did not
/// run. The card's chips read the match, and the deepest names the gate that refused it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PrefixLookup {
    pub content: Option<PrefixEntry>,
    pub content_match: Option<PrefixEntry>,
    #[serde(rename = "static")]
    pub static_: Option<PrefixEntry>,
    pub static_match: Option<PrefixEntry>,
    pub with_main: bool,
}

/// One entry the rung walk visited on a member: the boundary's hash as the affinity map keys it (64 lowercase hex
/// characters), the entry's fields, and the gate that refused it (`lane`, `expired`, `incarnation`, `static_chain`,
/// `not_admitted`, `size_gate`, `at_cap`, `no_fit`, `winding_down`) or `None` for an accepted one.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PrefixEntry {
    pub hash: String,
    pub depth: u32,
    pub prefix_tokens: u64,
    pub written_at: i64,
    pub ttl_ms: i64,
    pub live: bool,
    pub refused_by: Option<&'static str>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ObstacleFacts {
    pub name: &'static str,
    pub reason: Option<String>,
    /// A cooldown's scope word (`account`, `fast`, `fast_credits` or `model:<id>`), `None` on every other obstacle.
    pub scope: Option<String>,
    pub window: Option<String>,
    pub until: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct WalkStep {
    pub step: &'static str,
    pub verdict: &'static str,
    pub facts: Vec<Fact>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Fact {
    pub key: &'static str,
    pub value: FactValue,
    pub account_id: Option<String>,
    pub unit: Option<&'static str>,
}

impl Fact {
    fn of(key: &'static str, value: FactValue) -> Fact {
        Fact {
            key,
            value,
            account_id: None,
            unit: None,
        }
    }

    pub(crate) fn bool(key: &'static str, value: bool) -> Fact {
        Fact::of(key, FactValue::Bool(value))
    }

    pub(crate) fn int(key: &'static str, value: i64) -> Fact {
        Fact::of(key, FactValue::Int(value))
    }

    /// A count or a size the engine holds unsigned, saturating at `i64::MAX`.
    pub(crate) fn count(key: &'static str, value: u64) -> Fact {
        Fact::int(key, i64::try_from(value).unwrap_or(i64::MAX))
    }

    pub(crate) fn number(key: &'static str, value: f64) -> Fact {
        Fact::of(key, FactValue::Number(value))
    }

    pub(crate) fn text(key: &'static str, value: impl Into<String>) -> Fact {
        Fact::of(key, FactValue::Text(value.into()))
    }

    pub(crate) fn list(key: &'static str, value: Vec<String>) -> Fact {
        Fact::of(key, FactValue::List(value))
    }

    pub(crate) fn unit(self, unit: &'static str) -> Fact {
        Fact {
            unit: Some(unit),
            ..self
        }
    }

    pub(crate) fn about(self, account_id: &str) -> Fact {
        Fact {
            account_id: Some(account_id.to_string()),
            ..self
        }
    }
}

/// A fact's value as its bare JSON form, so a reader takes the number, the word or the list without a tag.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum FactValue {
    Bool(bool),
    Int(i64),
    Number(f64),
    Text(String),
    List(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Outcome {
    /// `placed`, `renewed`, `moved`, `held`, `exhausted` or `refused`. A probe's decision keeps its kind and the
    /// request's `probe` flag marks it.
    pub kind: &'static str,
    pub account_id: Option<String>,
    pub from_account_id: Option<String>,
    pub upstream_model: Option<String>,
    pub tier: Option<Tier>,
    pub strategy: &'static str,
    pub rule: Option<&'static str>,
    pub rung: Option<Placement>,
    pub in_overage: bool,
    pub pin_written: Option<PinWritten>,
    /// The routing task's own emits, in the order they follow the decision on the broadcast: none for a decision
    /// that moved no pin, one for a fresh pin, a move or an expiry, two for an expired pin the selection replaced
    /// (`pin_expired` then `pin_created`). Filled after the selection and before the record leaves the task.
    pub pin_events: Vec<PinEventFacts>,
    pub hold: Option<HoldOutcome>,
    pub exhaustion: Option<ExhaustionFacts>,
    pub refusal: Option<RefusalFacts>,
    pub cohort_hold: Option<CohortHold>,
    /// The pins the shedding round this decision ran marked, or `None` when no round ran.
    pub shed_marks: Option<Vec<PinKeyFacts>>,
    /// The mark this decision cleared, `None` when none stood or it stands on.
    pub mark_cleared: Option<MarkClearedFacts>,
    /// What the selection booked on the chosen account, `None` for an outcome that books nothing.
    pub reservation: Option<ReservationFacts>,
    /// Why the failover this decision lands moved the session, `None` for every other decision.
    pub cause: Option<MoveCause>,
}

/// Why a failover moved the session: the cooldown's row, or the mark's state. Serialized under `cause` on the outcome
/// and the event, `None` for a rule's move.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
#[serde(untagged)]
pub enum MoveCause {
    Cooldown {
        scope: String,
        reason: String,
        window: Option<String>,
    },
    Mark {
        state: &'static str,
        cause: &'static str,
    },
}

/// A mark the decision cleared: `healed` when the heal check found the window back at its test's line at the pin's
/// request (the projection at or under its round's limit, or on a 5-hour mark of a pool that slows its pins the stretch
/// at or under the threshold, the read's horizon (the window's reset or the account's end where that comes first) at
/// or within the threshold or the stretch test's projection at or under the ceiling) or found that no test reads the
/// window on the account any more, `moved` when the pin left the account the mark was made on, `released` when the
/// pool's load shedding was off at the pin's request.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct MarkClearedFacts {
    pub reason: &'static str,
    pub marked_at: i64,
    pub marked_on: String,
    pub marked_window: String,
    /// The healing projection, on `healed`. Where the heal read the stretch it is the demand's at the read's horizon
    /// less the threshold, or the prediction where that instant has passed. `None` where no test reads the window on
    /// the account any more.
    pub projection: Option<f64>,
    /// The stretch and the pool's threshold the heal read, on a mark that healed on its stretch. None otherwise.
    pub stretch_ms: Option<i64>,
    pub threshold_ms: Option<i64>,
    /// The line the healing projection read at or under, on a mark the projection healed: 1.0 where the heal's
    /// horizon was bound to the wall, the window's ceiling where it was bound to the span or where the stretch test's
    /// projection of a 5-hour mark read at or under it. `None` where the heal read the stretch, whose figures
    /// `stretch_ms` and `threshold_ms` carry, where no test reads the window on the account any more, and under
    /// `moved` and `released`.
    pub limit: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PinWritten {
    pub action: &'static str,
    pub epoch: u64,
    pub lane: String,
    pub refresh_stamped: bool,
    pub hashes_stamped: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PinEventFacts {
    pub kind: &'static str,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct HoldOutcome {
    pub account_id: String,
    pub cohort: Option<String>,
    /// The longest the hold may last: the pool's `slow_down_hold_seconds` under `slow_down` and `rewrite`, its
    /// `retry_in_place_seconds` under `cap` and `reset`.
    pub bound_ms: i64,
    /// `cap` for a hold on a slot, `reset` for a spent window about to reset, `slow_down` for a slowed pin's wait
    /// before its head, `rewrite` for a moved pin's wait for the head of the request that carried the move.
    pub reason: HoldReason,
    /// The instant the request waits for: under `reset` the later of the spent window's reset and the end of the
    /// account's cooldown, under `slow_down` the pin's deadline, under `rewrite` the first request's dispatch plus the
    /// cap. `None` under `cap`.
    pub until: Option<i64>,
    /// The factor the hold was sized from: the account's factor pulled toward 1 by the ramp, the shed line's `ramp`.
    /// `Some` under `slow_down`, `None` otherwise.
    pub factor: Option<f64>,
    /// The speed the account's holds realize together. `Some` under `slow_down`, `None` otherwise.
    pub speed: Option<f64>,
    /// The account's stretch at the read. `Some` under `slow_down`, `None` otherwise.
    pub stretch_ms: Option<i64>,
    /// The pool's `slow_down_stretch_seconds`. `Some` under `slow_down`, `None` otherwise.
    pub threshold_ms: Option<i64>,
    /// The pin's cycle the hold was sized from. `Some` under `slow_down`, `None` otherwise.
    pub cycle_ms: Option<i64>,
    /// The request whose head the hold waits for. `Some` under `rewrite`, `None` under the other reasons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<String>,
}

/// The booking a move or a placement made on its destination, as the `reserve` step states it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ReservationFacts {
    pub account_id: String,
    /// The rewrite's share per plan window, what the destination's prediction carries until the usage replaces it.
    pub rewrite: BTreeMap<String, f64>,
    /// The pin's burn per plan window in share per hour, the unit `CandidateFacts.burn` states, converted from the
    /// share per second the booking holds.
    pub burn: BTreeMap<String, f64>,
    pub expires_at: i64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ExhaustionFacts {
    pub kind: &'static str,
    pub deadline: Option<i64>,
    pub window: Option<String>,
    pub reason: Option<String>,
    pub obstacle: Option<&'static str>,
    /// The HTTP status of the exhaustion's answer: what `exhaustion_status` returns for the exhaustion and for whether
    /// the request was held at the cap with no leg dialed.
    pub status: u16,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct RefusalFacts {
    /// The refusal's kind: `key` for the router's own refusals, a resolve refusal among them, `client` for the relay's
    /// drift and contract refusals, `guardrail` for a guardrail's block.
    pub kind: &'static str,
    /// The refusal's structured word, which the console keys its labels on: a key refusal's variant in snake case,
    /// `model_not_allowed` for a resolve refusal, `contract` for the relay's refusal of a Claude Code request that
    /// lacks an item of the contract, `drift` for the relay's refusal of a drifted client, `guardrail_blocked` for a
    /// guardrail's block.
    pub code: &'static str,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PinKeyFacts {
    pub key_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub model: String,
}

/// What a shedding round read and did, for the round's event. The record keeps the marks alone. The trigger is the
/// projection of `window`, the 5-hour window, at `horizon` over `ceiling`. `burn_sum`, `excess`, `target` and `removed`
/// are shares of that window per hour.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ShedRoundFacts {
    pub window: String,
    /// The prediction at the round's instant.
    pub utilization: f64,
    /// The projection at `horizon` that fired the round.
    pub projection: f64,
    pub horizon: i64,
    pub ceiling: f64,
    /// `projection` when the projection at the window's horizon fired the round, `slow_down` when the stretch did.
    /// Under `slow_down` the horizon is the read's horizon less the threshold, and the projection, the excess and the
    /// pins' burn are the demand's.
    pub trigger: &'static str,
    /// The account's stretch when the stretch fired the round, `None` under `projection`.
    pub stretch_ms: Option<i64>,
    /// The pool's `slow_down_stretch_seconds` when the stretch fired the round, `None` under `projection`.
    pub threshold_ms: Option<i64>,
    /// The account's factor at the round, `None` where the account has no slow-down read.
    pub factor: Option<f64>,
    /// `window_share` or `usd`, the unit the round read its pins in: the span's average share of the window that fired,
    /// or the plain copy in dollars at `now` with the pin's fast usage and the usage of the client's own classifier
    /// calls beside it.
    pub unit: &'static str,
    /// `pro_week`: the unit of every pin's `rewrite`, the share of the Pro 7-day window a Pro account would spend on
    /// the pin's rewrite. Absent from an event an earlier build wrote, whose figure a reader prints as stored.
    pub rewrite_unit: &'static str,
    pub burn_average_seconds: u64,
    pub shed_cap: f64,
    pub burn_sum: f64,
    pub excess: f64,
    pub target: f64,
    /// The least share of the rest a pin marked in place of a covering one burns, the build's constant at the round:
    /// a reader of an older event compares a `sliver` row's burn with the share that round applied.
    pub mark_share: f64,
    pub removed: f64,
    pub warm_sessions: &'static str,
    pub pins: Vec<ShedPinFacts>,
    pub marks: Vec<PinKeyFacts>,
    /// `marked N` or `nothing_to_mark`.
    pub outcome: String,
    /// `None` after marks, else the deepest skip class any walked pin reached (`last_pin`, `no_runway`, `sliver`,
    /// `standing` or `unpriced`), or where no pin was walked the word a left-out pin carries (`account_bound`, `ended`
    /// or `no_burn`), else `unpriced`.
    pub reason: Option<&'static str>,
    pub dwell_seconds: u64,
    pub dwell_until: i64,
}

/// One of the pool's pins on the account its round ran on: those in the round in its order, then those it left out (a
/// fast-lane pin, a pin whose agent ended, a pin whose session holds account state and a pin with no priced burn on the
/// window). A pin there under a key of a pool the account left is in no round and is not listed here. `burn`,
/// `per_rewrite` and `per_drop` are shares of the trigger's window, the burn per hour, and `rewrite` the Pro-week
/// figure of the pin's rewrite.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ShedPinFacts {
    pub key_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub model: String,
    pub cold: bool,
    pub burn: Option<f64>,
    pub last_input_tokens: u64,
    /// The thinking the round read as dropped by the pin's move, in tokens. Null where the pair of the pin's account
    /// and its destination reads kept or unobserved, and where the round found no destination.
    pub dropped_thinking_tokens: Option<u64>,
    pub per_rewrite: Option<f64>,
    /// The pin's burn over the thinking its move would drop at the weight of output, the key a round orders a cold pin
    /// by outside `warm_sessions` `always`. Null where the move drops no thinking or the cost model gives the drop no
    /// weight, for a pin with no priced burn and for a pin the round left out. A share of the trigger's window in each
    /// round, as `burn` and `per_rewrite` are. A round whose `unit` is dollars orders by the dollar burn, so there the
    /// row's place in the list states the pin's rank.
    pub per_drop: Option<f64>,
    pub marked: bool,
    /// The pin's rewrite as the Pro-week figure, the share of the Pro 7-day window a Pro account would spend on it,
    /// `None` where the cost model cannot size it, where the pin has no destination, or where the pick never read it.
    pub rewrite: Option<f64>,
    /// The window the write's share was read on, `seven_day` or the pin's model week. `None` where the pick never read
    /// the pin, where the pin's cost on that window is none, even where `rewrite` holds a 7-day figure, and where
    /// `rewrite` reads none while the drop's share stands.
    pub rewrite_window: Option<&'static str>,
    /// The destination the round found for the pin.
    pub planned: Option<String>,
    pub runway_ms: Option<i64>,
    /// `account_bound`, `ended`, `fast_lane`, `last_pin`, `no_burn`, `no_runway`, `sliver`, `standing` or `unpriced`.
    pub skip: Option<&'static str>,
    /// `cheapest` for the pin the round marked as the cheapest one whose burn covers what the target still asked,
    /// else `current` for the request's own pin.
    pub note: Option<&'static str>,
}

/// The list route's decision row before the ledger joins the attempt and the request: what the router has in hand
/// when the decision is made, so the route never decodes a frame.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct DecisionSummary {
    pub kind: &'static str,
    pub probe: bool,
    pub by: By,
    pub fact: Vec<SummaryFact>,
    pub rule: Option<&'static str>,
    pub strategy: &'static str,
    pub tier: Option<Tier>,
    pub rung: Option<Placement>,
    pub score: Option<Score>,
    pub runner_up: Option<Score>,
    pub skipped: u32,
    pub warmth: Option<WarmthFacts>,
    pub hold: Option<HoldOutcome>,
    pub exhaustion: Option<ExhaustionFacts>,
    pub refusal: Option<RefusalFacts>,
    pub fast: bool,
}

/// `kind` is `rule`, `rung`, `strategy`, `hold`, `exhaustion`, `refusal` or `none`, and `value` the rule's, the
/// rung's, the strategy's, the hold's place, the exhaustion's kind or the refusal's kind.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct By {
    pub kind: &'static str,
    pub value: String,
    pub tier: Option<Tier>,
}

/// `key` is one of the list route's fact keys, and `unit` one of `ms`, `tokens`, `percent`, `percent_per_hour`,
/// `usd`, `time`, `count`, `text`.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SummaryFact {
    pub key: &'static str,
    pub value: FactValue,
    pub unit: Option<&'static str>,
    pub entity: Option<FactEntity>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FactEntity {
    pub kind: &'static str,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Score {
    pub account_id: String,
    pub score: f64,
    pub unit: &'static str,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct WarmthFacts {
    pub verdict: &'static str,
    pub cause: &'static str,
}

/// One row the affinity map persisted for a completed answer, for the `cache_map` of the decision that selected it.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct CacheMapEntry {
    /// `message` or `static`, the chain the row belongs to.
    pub tier: &'static str,
    /// The boundary's place in its chain, counted from 1.
    pub depth: u32,
    pub prefix_tokens: u64,
    pub ttl_ms: i64,
    pub account_id: String,
}

/// The deepest entry that a `warm_prefix_expired` event names: the members of a cache map row and the entry's own
/// write instant, which with `ttl_ms` says when its cache lifetime ended.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ExpiredPrefix {
    /// `message` or `static`, the chain the entry belongs to.
    pub tier: &'static str,
    /// The boundary's place in its chain, counted from 1.
    pub depth: u32,
    pub prefix_tokens: u64,
    pub ttl_ms: i64,
    pub account_id: String,
    /// The entry's own write instant in Unix milliseconds.
    pub written_at: i64,
}

/// The identity a refused request has before any selection: what the relay holds at its own refusal sites and what
/// the task reads off a `SelectRequest` at its three. `attempt` and `seq` are 1 for a relay refusal, the request's
/// one decision, and `at` and the client's version are as the relay read them. The relay records three refusals before
/// it builds a selection: a client drift leaves the class and the flags at their empty values, a contract refusal
/// and a guardrail's block carry the class and the `count` and `probe` flags they read, and each of the three leaves
/// the parent agent, the lane, the chains, the accounts attempted and the holds at their empty values.
#[derive(Clone, Debug, PartialEq)]
pub struct RefusedRequest {
    pub request_id: String,
    pub attempt: u32,
    pub seq: u32,
    pub at: i64,
    pub key_id: String,
    pub key_generation: i64,
    pub agent_id: String,
    pub parent_agent_id: Option<String>,
    pub session_id: Option<String>,
    pub request_class: Option<String>,
    pub canonical_model: String,
    pub lane: LaneFacts,
    pub flags: RequestFlags,
    pub chain: ChainFacts,
    pub attempted: Vec<String>,
    pub holds: Vec<HoldFacts>,
    pub client: ClientClass,
    pub client_version: Option<String>,
}

impl From<&SelectRequest> for RefusedRequest {
    fn from(request: &SelectRequest) -> RefusedRequest {
        RefusedRequest {
            request_id: request.request_id.clone(),
            attempt: request.attempt,
            seq: request.seq,
            at: request.now,
            key_id: request.key_id.clone(),
            key_generation: request.key_generation,
            agent_id: request.agent_id.clone(),
            parent_agent_id: request.parent_agent_id.clone(),
            session_id: Some(request.session_id.clone()),
            request_class: request.request_class.clone(),
            canonical_model: request.canonical_model.clone(),
            lane: LaneFacts::of(&request.lane),
            flags: RequestFlags::of(request),
            chain: ChainFacts::of(request),
            attempted: request.attempted.clone(),
            holds: request.holds.clone(),
            client: request.client,
            client_version: None,
        }
    }
}

impl DecisionRecord {
    /// The record of a request refused before the engine ran: the request block from what the refusal site held, no
    /// pin block (`pin_reason` `not_looked_up`, since the refusal precedes the lookup), the settings when the key and
    /// its pool are still in the snapshot and `None` otherwise, no candidate, a two-line walk (`admission` `refused`
    /// with the reason, `selection` `not_run`) and a `refused` outcome carrying `refusal`. The summary reads `by`
    /// `refusal` and one fact: `client`, the client's version, for the kind `client`, a drift or a contract refusal,
    /// whose reason names its trigger or its missing item alone, and `key` for a key, a resolve or a guardrail
    /// refusal, whose reason is the refusal's `Display` or the guardrail's name as the block answers it.
    pub fn refused(
        request: &RefusedRequest,
        snapshot: &RegistrySnapshot,
        refusal: &RefusalFacts,
    ) -> (DecisionRecord, DecisionSummary) {
        let key = snapshot.key(&request.key_id);
        let pool = key.and_then(|key| snapshot.pool(&key.pool_id));
        let strategy = pool.map_or("", |pool| pool.strategy.as_str());
        let record = DecisionRecord {
            version: RECORD_VERSION,
            request: RequestFacts::of(
                request.clone(),
                key.map(|key| key.pool_id.clone()).unwrap_or_default(),
                snapshot.revision,
            ),
            pin: None,
            pin_reason: Some("not_looked_up"),
            settings: pool.map(settings_of),
            candidates: Vec::new(),
            walk: vec![
                WalkStep {
                    step: "admission",
                    verdict: "refused",
                    facts: vec![Fact::text("reason", refusal.reason.as_str())],
                },
                WalkStep {
                    step: "selection",
                    verdict: "not_run",
                    facts: Vec::new(),
                },
            ],
            outcome: Outcome {
                kind: "refused",
                account_id: None,
                from_account_id: None,
                upstream_model: None,
                tier: None,
                strategy,
                rule: None,
                rung: None,
                in_overage: false,
                pin_written: None,
                pin_events: Vec::new(),
                hold: None,
                exhaustion: None,
                refusal: Some(refusal.clone()),
                cohort_hold: None,
                shed_marks: None,
                mark_cleared: None,
                reservation: None,
                cause: None,
            },
        };
        let fact = if refusal.kind == "client" {
            SummaryFact {
                key: "client",
                value: FactValue::Text(
                    request
                        .client_version
                        .clone()
                        .unwrap_or_else(|| "unknown".into()),
                ),
                unit: Some("text"),
                entity: None,
            }
        } else {
            key_fact(&request.key_id)
        };
        let summary = DecisionSummary {
            kind: "refused",
            probe: request.flags.probe,
            by: By {
                kind: "refusal",
                value: refusal.kind.to_string(),
                tier: None,
            },
            fact: vec![fact],
            rule: None,
            strategy,
            tier: None,
            rung: None,
            score: None,
            runner_up: None,
            skipped: 0,
            warmth: None,
            hold: None,
            exhaustion: None,
            refusal: Some(refusal.clone()),
            fast: request.flags.fast,
        };
        (record, summary)
    }
}

/// A key, resolve or guardrail refusal's summary fact: the key it turned away, drawn as a link.
pub(crate) fn key_fact(key_id: &str) -> SummaryFact {
    SummaryFact {
        key: "key",
        value: FactValue::Text(key_id.to_string()),
        unit: None,
        entity: Some(FactEntity {
            kind: "key",
            id: key_id.to_string(),
        }),
    }
}

/// The settings block as the pool reads when the decision ran.
pub(crate) fn settings_of(pool: &PoolRow) -> Settings {
    Settings {
        strategy: pool.strategy.as_str(),
        prefer_subscription: pool.prefer_subscription,
        overage_policy: pool.overage_policy.as_str(),
        affinity_ttl_seconds: pool.affinity_ttl_seconds,
        affinity_mode: pool.affinity.mode.as_str(),
        session_placement: pool.affinity.session_placement.as_str(),
        min_shared_prefix_tokens: pool.affinity.min_shared_prefix_tokens,
        subagent_placement: pool.affinity.subagent_placement.as_str(),
        five_hour_ceiling: pool.five_hour_ceiling,
        weekly_ceiling: pool.weekly_ceiling,
        load_shedding: pool.shedding.load_shedding,
        protect_fable_allowance: pool.protect_fable_allowance.as_str(),
        migrate_when_spent: pool.shedding.migrate_when_spent,
        overage_move_grace_minutes: pool.failover.overage_move_grace_minutes,
        wind_down_minutes: pool.failover.wind_down_minutes,
        return_to_plan: pool.failover.return_to_plan.as_str(),
        return_to_plan_dwell_seconds: pool.failover.return_to_plan_dwell_seconds,
        shed_cap: pool.shedding.shed_cap,
        burn_average_seconds: pool.shedding.burn_average_seconds,
        shed_dwell_seconds: pool.shedding.shed_dwell_seconds,
        warm_sessions: pool.shedding.warm_sessions.as_str(),
        slow_down: pool.slow_down.slow_down,
        slow_down_stretch_seconds: pool.slow_down.slow_down_stretch_seconds,
        slow_down_hold_seconds: pool.slow_down.slow_down_hold_seconds,
        in_flight_cap: pool.failover.in_flight_cap,
        retry_in_place_seconds: pool.failover.retry_in_place_seconds,
        pool_updated_at: pool.updated_at,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn entry(hash: &str, depth: u32, refused_by: Option<&'static str>) -> PrefixEntry {
        PrefixEntry {
            hash: hash.into(),
            depth,
            prefix_tokens: 1_200,
            written_at: 1_000,
            ttl_ms: 300_000,
            live: true,
            refused_by,
        }
    }

    fn renewal() -> DecisionRecord {
        DecisionRecord {
            version: RECORD_VERSION,
            request: RequestFacts {
                request_id: "r-1".into(),
                attempt: 1,
                seq: 1,
                at: 2_000,
                received_at: 1_990,
                key_id: "k".into(),
                key_generation: 1,
                pool_id: "p".into(),
                session_id: Some("s1".into()),
                agent_id: "main".into(),
                parent_agent_id: None,
                client_class: "claude_code",
                request_class: Some("main".into()),
                canonical_model: "claude-sonnet-5".into(),
                lane: LaneFacts {
                    speed: "standard".into(),
                    thinking: "none".into(),
                    effort: "-".into(),
                },
                flags: RequestFlags {
                    fast: false,
                    count: false,
                    probe: false,
                    portable: true,
                    marker: true,
                    context_compacted: false,
                },
                chain: ChainFacts {
                    static_boundaries: 1,
                    boundaries: 2,
                    static_hash: true,
                },
                attempted: Vec::new(),
                holds: Vec::new(),
                registry_revision: 7,
                body_tokens: Some(1_200),
            },
            pin: Some(PinFacts {
                found: "live",
                account_id: Some("a".into()),
                epoch: Some(3),
                incarnation: Some(1),
                created_at: Some(500),
                last_used_at: Some(1_500),
                last_refresh_at: Some(1_500),
                idle_ms: Some(500),
                refresh_age_ms: Some(500),
                lane: Some("claude-sonnet-5|standard|none|-".into()),
                shed: None,
                marked: false,
                warmth: Some("refresh"),
                warmth_cause: Some("class_refreshes"),
                released: Vec::new(),
                marked_at: None,
                marked_on: None,
                marked_window: None,
                cycle_ms: None,
                slow_down_until: None,
            }),
            pin_reason: None,
            settings: Some(Settings {
                strategy: "priority",
                prefer_subscription: true,
                overage_policy: "allow",
                affinity_ttl_seconds: 3_600,
                affinity_mode: "when_cached",
                session_placement: "warm_prefix",
                min_shared_prefix_tokens: 1_024,
                subagent_placement: "with_main",
                five_hour_ceiling: 0.95,
                weekly_ceiling: 1.0,
                load_shedding: true,
                protect_fable_allowance: "off",
                migrate_when_spent: true,
                overage_move_grace_minutes: 30,
                wind_down_minutes: 60,
                return_to_plan: "always",
                return_to_plan_dwell_seconds: 900,
                shed_cap: 0.5,
                burn_average_seconds: 1_800,
                shed_dwell_seconds: 900,
                warm_sessions: "stop_after_cold",
                slow_down: false,
                slow_down_stretch_seconds: 9_000,
                slow_down_hold_seconds: 120,
                in_flight_cap: 8,
                retry_in_place_seconds: 10,
                pool_updated_at: 100,
            }),
            candidates: vec![CandidateFacts {
                account_id: "a".into(),
                incarnation: 1,
                kind: "oauth",
                plan_tier: Some("max_5x".into()),
                enabled: true,
                state: "ready",
                priority: 0,
                tier: (0, 0, 0),
                in_overage: false,
                overage: None,
                in_flight: 1,
                in_flight_cap: 8,
                windows: BTreeMap::from([(
                    "five_hour",
                    WindowFacts {
                        utilization: 0.4,
                        reset: Some(18_000_000),
                        source: "head",
                        observed_at: 1_900,
                        age_ms: 100,
                        ahead: Some(-0.1),
                        projection: None,
                        horizon: None,
                        demand: None,
                        reserved: 0.0,
                    },
                )]),
                allowance_known: true,
                pace: None,
                budget: Vec::new(),
                cooldowns: Vec::new(),
                credits: None,
                term: None,
                prefix: PrefixLookup {
                    content: None,
                    content_match: None,
                    static_: Some(entry(&"a".repeat(64), 2, Some("expired"))),
                    static_match: Some(entry(&"b".repeat(64), 1, None)),
                    with_main: false,
                },
                obstacle: None,
                closed: None,
                partition: None,
                rank: None,
                score: None,
                verdict: "renewed",
                runway_ms: None,
                fit: None,
                binding: None,
                burn: BTreeMap::new(),
                factor: None,
            }],
            walk: vec![WalkStep {
                step: "pin",
                verdict: "match",
                facts: vec![Fact {
                    key: "found",
                    value: FactValue::Text("live".into()),
                    account_id: Some("a".into()),
                    unit: None,
                }],
            }],
            outcome: Outcome {
                kind: "renewed",
                account_id: Some("a".into()),
                from_account_id: Some("a".into()),
                upstream_model: Some("claude-sonnet-5".into()),
                tier: None,
                strategy: "priority",
                rule: None,
                rung: None,
                in_overage: false,
                pin_written: Some(PinWritten {
                    action: "renewed",
                    epoch: 3,
                    lane: "claude-sonnet-5|standard|none|-".into(),
                    refresh_stamped: true,
                    hashes_stamped: true,
                }),
                pin_events: Vec::new(),
                hold: None,
                exhaustion: None,
                refusal: None,
                cohort_hold: None,
                shed_marks: None,
                mark_cleared: None,
                reservation: None,
                cause: None,
            },
        }
    }

    /// A refusal for a missing session header names no session, so the record's member stays optional and reads
    /// null on the wire under its own name.
    #[test]
    fn a_contract_refusal_for_a_missing_session_header_records_no_session() {
        let snapshot =
            RegistrySnapshot::from_load(phoebis_store::RegistryLoad::default(), [0; 32], 0, 1);
        let (record, _) = DecisionRecord::refused(
            &RefusedRequest {
                request_id: "r-1".into(),
                attempt: 1,
                seq: 1,
                at: 1_000,
                key_id: "k".into(),
                key_generation: 1,
                agent_id: "main".into(),
                parent_agent_id: None,
                session_id: None,
                request_class: None,
                canonical_model: "claude-sonnet-5".into(),
                lane: Default::default(),
                flags: Default::default(),
                chain: Default::default(),
                attempted: Vec::new(),
                holds: Vec::new(),
                client: ClientClass::ClaudeCode,
                client_version: Some("2.1.269".into()),
            },
            &snapshot,
            &RefusalFacts {
                kind: "client",
                code: "contract",
                reason: "session_header".into(),
            },
        );
        let json = serde_json::to_value(&record).unwrap();
        assert_eq!(
            json["request"].get("session_id"),
            Some(&serde_json::Value::Null),
            "{json}"
        );
    }

    /// The object's member names as a set: the console's decoder reads the record by name, so the order serde writes
    /// them in is no contract.
    fn keys(value: &serde_json::Value) -> BTreeSet<&str> {
        value
            .as_object()
            .expect("an object")
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn a_record_serializes_its_blocks_settings_and_prefix_entries_under_their_wire_names() {
        let value = serde_json::to_value(renewal()).expect("the record serializes");
        assert_eq!(
            keys(&value),
            BTreeSet::from([
                "version",
                "request",
                "pin",
                "pin_reason",
                "settings",
                "candidates",
                "walk",
                "outcome"
            ]),
            "the blocks: what came in, the pin, the settings, the members, the steps, the answer"
        );
        assert_eq!(
            keys(&value["settings"]),
            BTreeSet::from([
                "strategy",
                "prefer_subscription",
                "overage_policy",
                "affinity_ttl_seconds",
                "affinity_mode",
                "session_placement",
                "min_shared_prefix_tokens",
                "subagent_placement",
                "five_hour_ceiling",
                "weekly_ceiling",
                "load_shedding",
                "protect_fable_allowance",
                "migrate_when_spent",
                "overage_move_grace_minutes",
                "wind_down_minutes",
                "return_to_plan",
                "return_to_plan_dwell_seconds",
                "shed_cap",
                "burn_average_seconds",
                "shed_dwell_seconds",
                "warm_sessions",
                "slow_down",
                "slow_down_stretch_seconds",
                "slow_down_hold_seconds",
                "in_flight_cap",
                "retry_in_place_seconds",
                "pool_updated_at"
            ]),
            "the settings, each named by the `PoolRow` field it is read from"
        );
        let prefix = &value["candidates"][0]["prefix"];
        assert_eq!(
            keys(prefix),
            BTreeSet::from([
                "content",
                "content_match",
                "static",
                "static_match",
                "with_main"
            ])
        );
        assert_eq!(
            (&prefix["static"]["hash"], &prefix["static"]["refused_by"]),
            (
                &serde_json::json!("a".repeat(64)),
                &serde_json::json!("expired")
            )
        );
        assert_eq!(
            (
                &prefix["static_match"]["hash"],
                &prefix["static_match"]["refused_by"]
            ),
            (&serde_json::json!("b".repeat(64)), &serde_json::Value::Null)
        );
        assert_eq!(value["walk"][0]["facts"][0]["value"], "live");
        assert_eq!(value["pin_reason"], serde_json::Value::Null);
    }

    #[test]
    fn a_refusal_s_code_is_the_key_refusal_in_snake_case_or_the_resolve_refusal_s_word() {
        use crate::select::Refusal;
        use crate::{KeyRefusal, ResolveError};
        let codes = [
            (Refusal::Key(KeyRefusal::Disabled), "disabled"),
            (Refusal::Key(KeyRefusal::Expired), "expired"),
            (Refusal::Key(KeyRefusal::PoolDisabled), "pool_disabled"),
            (Refusal::Key(KeyRefusal::PoolMissing), "pool_missing"),
            (Refusal::Key(KeyRefusal::Replaced), "replaced"),
            (Refusal::Key(KeyRefusal::Revoked), "revoked"),
            (Refusal::Key(KeyRefusal::Unknown), "unknown"),
            (
                Refusal::Resolve(ResolveError::ModelNotAllowed),
                "model_not_allowed",
            ),
        ];
        for (refusal, code) in codes {
            assert_eq!(refusal.code(), code, "{refusal:?}");
        }
    }
}
