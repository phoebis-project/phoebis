//! The router task: one loop that owns the routing state, answers selections over a channel, reloads the
//! registry snapshot on request, folds the readings and the usage the relay and the poll report, and writes state
//! through a single writer so the store sees every change in the order the loop made it.

use std::collections::{btree_map, BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use phoebis_oauth::{Clock, LandedMark, UsageSnapshot};
use phoebis_store::{
    AccountState, BindCauseKind, BindClass, BindingReason, Cancellation, CooldownRow,
    CooldownScope, LapsedAgentRow, OveragePolicy, PinBind, PinBurn, PinKey, PinRow, PoolRow,
    RegistryLoad, RekeyWrite, RoutingLoad, RoutingTx, ShedRoundRow, StateCause, Store, StoreError,
    ThinkingSum,
};
use tokio::sync::{broadcast, mpsc, oneshot, Notify};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::affinity::{
    AffinityMap, AffinityReport, AffinityRow, ConversationLookup, ConversationMatch,
    ConversationQuery, PredecessorQuery, PurgedEntry,
};
use crate::record::{
    BudgetFacts, CacheMapEntry, DecisionRecord, DecisionSummary, ExpiredPrefix, MarkClearedFacts,
    MoveCause, PinEventFacts, RefusalFacts, RefusedRequest, ShedRoundFacts,
};
use crate::select::{
    account_end, admits_lapsed, budget_facts, burn_unit, carries_conversation, closed_at, decide,
    fable_figure, fresh_fit, fresh_prior, granted_runway, keyed_in, lane_is_fast, lapsed_record,
    lapsed_request, line_on, line_zeroes, longest_runway, mark_cleared_of, obstacle_on, pace_of,
    projection_of, projections_of, reads_spent, runway, slow_down_ramp, spend_spent,
    spent_plan_windows, standing_eligible, standing_line_window, standing_move_read,
    standing_request, standing_spent_move, zeroes_lapsed_sums, zeroes_sums, BurnRead, Decided,
    FailedOver, Figures, FitRead, FitWord, HoldReason, Holder, Judge, Judged, JudgedCharge,
    LandingFigures, Line, MoveRead, Obstacle, Portability, Projection, ProjectionMemo, ReadContext,
    Refusal, SelectRequest, SelectResult, MAIN_AGENT, RATE_LIMIT_REASON, RETRY_AFTER_WINDOW,
};
use crate::state::{
    all_plan_windows, budget_reached, burn_average_ms, burn_decayed, ceiling,
    default_burn_average_ms, fold_usage, is_plan_window, is_weekly_window, latest_full_reset,
    mark_holds, oldest_kept_hour, plan_windows, round_in_dwell, shed_dwell_ms, slow_down_hold_ms,
    spend_reset_estimate, standing_mark, trace_stands, wait_until, warm, AccountTicket, BurnUnit,
    CreditsState, DroppedBlocks, EvidenceSource, InFlight, MemberSpend, Observation,
    OverageEvidence, PinRef, PinUsage, RateTable, Recorded, ResetHold, RoutingState, SharePricer,
    SlowDownEdge, SlowDownTotals, SpendWindow, StateWrite, UtilizationSample, WindowReading,
    WindowSource, FIVE_HOUR, HALF_PERCENT, HEAD_PERCENT, HOUR_MS, SEVEN_DAY, SEVEN_DAY_FABLE,
};
use crate::windows::MODEL_WINDOWS;
use crate::{
    model_week, resolve, term, window_for, window_length_ms, Candidate, Presented, RegistrySnapshot,
};

/// The router loop's command queue size, which `/admin/system` reports. A report that finds the queue full waits for a
/// slot; one the closed queue refuses at shutdown is dropped and counted under its kind.
pub const COMMANDS: usize = 4_096;

/// The pool a pin of a key the snapshot no longer holds counts under. The ledger files a key, pool or account a
/// request never reached under this id too, so the pin's pool label is one the rollup rows use.
pub const UNATTRIBUTED_POOL: &str = "-";

/// Batches the state writer's channel holds; past it the loop keeps the writes in memory, coalesced by row, so a
/// stalled disk costs memory proportional to the state the caps already bound and never to the request rate.
pub const WRITER_DEPTH: usize = 1_024;

/// The state writer as the system page and the scrape read it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WriterStatus {
    /// Batches waiting in the writer's channel now.
    pub depth: usize,
    /// Writes held in memory because the channel was full, one per row.
    pub deferred: usize,
    /// From a write the full channel could not take until the writes held in memory are queued again.
    pub degraded: bool,
    /// Batches a database-wide failure stopped since start, a retried remainder counted again.
    pub failed_batches: u64,
}

const EVENTS: usize = 1_024;

/// The quota poll's scheduler takes each restart as it arrives, so the channel holds what lands during one pass over
/// the slots, and a restart a receiver loses waits for the cadence.
const RESTARTS: usize = 64;

const ACTIONS: usize = 256;

/// How long after a failover's invalidation the next pin for the same triple counts as a migration. Past it the pin
/// counts as a lapsed agent's return. A failover re-selects within one request, well inside this.
const MIGRATION_WINDOW_MS: i64 = 60_000;

/// The pin a failover invalidated, or one the purge took off an account the registry no longer holds, kept for its
/// `life` so the landing reads its figures and names its cause.
struct Invalidated {
    row: PinRow,
    life: Life,
}

/// How long an entry stands.
enum Life {
    /// `MIGRATION_WINDOW_MS` from the invalidation `at`, and a lapse writes nothing.
    Failover {
        /// `cooldown`, `fast_lane` or `mark`.
        reason: &'static str,
        at: i64,
        cause: Option<MoveCause>,
    },
    /// As long as `trace_stands` holds: the session of a deleted account keeps its move until its pool's affinity TTL
    /// has passed since its last use, its key is replaced or gone, its pool is gone, or an account is created again
    /// under the id. The purge's sweep or the session's next selection that lands a pin, whichever meets the lapse
    /// first, writes the expiry the purge held back.
    Pin,
}

impl Invalidated {
    /// The failover's reason, `deleted` for a deleted account's pin.
    fn reason(&self) -> &'static str {
        match self.life {
            Life::Failover { reason, .. } => reason,
            Life::Pin => "deleted",
        }
    }

    /// The list of the release that made the entry, which the landing's `pin_migrated` carries, and so does the
    /// `pin_expired` of a deleted account's lapse: empty for a failover, `deleted` for a deleted account's pin.
    fn released(&self) -> Vec<&'static str> {
        match self.life {
            Life::Failover { .. } => Vec::new(),
            Life::Pin => vec!["deleted"],
        }
    }

    fn cause(&self) -> Option<MoveCause> {
        match &self.life {
            Life::Failover { cause, .. } => cause.clone(),
            Life::Pin => None,
        }
    }

    /// Whether the entry still stands at `now` under `snapshot`, by its `life`.
    fn within(&self, now: i64, snapshot: &RegistrySnapshot) -> bool {
        match self.life {
            Life::Failover { at, .. } => now - at <= MIGRATION_WINDOW_MS,
            Life::Pin => trace_stands(snapshot, &self.row, now),
        }
    }

    /// The `pin_expired` a deleted account's trace writes as it lapses, `None` for a failover's entry.
    fn expiry(self, key: &PinKey, snapshot: &RegistrySnapshot, now: i64) -> Option<RouterEvent> {
        match self.life {
            Life::Failover { .. } => None,
            Life::Pin => Some(RouterEvent::pin_expired(
                key,
                &self.row.account_id,
                self.released(),
                key_pool_id(snapshot, &self.row.key_id),
                now,
            )),
        }
    }
}

/// A row or a lapsed agent's record that a session stands on, which `session_runways` reads the runways of, and where a
/// session stood before a landing: the row under its key or a failover's row, or a lapsed agent's record, which names
/// no epoch since its pin is gone.
#[derive(Clone, Copy)]
enum Stood<'a> {
    Row(&'a PinRow),
    Lapsed(&'a LapsedAgentRow),
}

impl<'a> Stood<'a> {
    fn account_id(self) -> &'a str {
        match self {
            Stood::Row(row) => &row.account_id,
            Stood::Lapsed(record) => &record.account_id,
        }
    }

    fn bind(self) -> Option<&'a PinBind> {
        match self {
            Stood::Row(row) => row.bind.as_ref(),
            Stood::Lapsed(record) => record.bind.as_ref(),
        }
    }

    fn auxiliary_only(self) -> bool {
        match self {
            Stood::Row(row) => row.auxiliary_only,
            Stood::Lapsed(record) => record.auxiliary_only,
        }
    }

    /// Whether the cache of the row or the record was cold at `now`.
    fn cold(self, now: i64) -> bool {
        match self {
            Stood::Row(row) => !warm(row, now),
            Stood::Lapsed(record) => record.cold_at <= now,
        }
    }
}

/// The account reason that a dropped-blocks key names, read off the key's suffix: a word of the key can hold a dot, so
/// a split at a dot could cut the type or the reason.
pub(crate) fn account_reason(key: &str) -> Option<BindingReason> {
    [BindingReason::EndUser, BindingReason::Organization]
        .into_iter()
        .find(|reason| {
            key.strip_suffix(reason.as_str())
                .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// Whether a dropped-blocks key names one of the two account reasons.
pub fn under_account_reason(key: &str) -> bool {
    account_reason(key).is_some()
}

/// How far apart two readings' resets may lie and still name one reset: a head names its resets in whole seconds and
/// the poll in milliseconds, so the two sources disagree about one reset by under a second, while a window's next
/// reset lands hours after the last. A reading that names a later reset, taken within it before the stored reset,
/// counts as past that reset, since the upstream's clock and the poll's lag put a reading that close on either side.
pub const RESET_SLACK_MS: i64 = 60_000;

/// Whether two readings' resets name one reset.
pub fn same_reset(a: i64, b: i64) -> bool {
    a.abs_diff(b) <= RESET_SLACK_MS.unsigned_abs()
}

/// Whether a reading's reset `next` lies more than `RESET_SLACK_MS` past the stored `reset_at`.
fn later_reset(reset_at: i64, next: i64) -> bool {
    next > reset_at.saturating_add(RESET_SLACK_MS)
}

/// Whether a reading taken at `observed_at` stands within `RESET_SLACK_MS` of `reset_at` or past it.
fn reached(reset_at: i64, observed_at: i64) -> bool {
    reset_at <= observed_at.saturating_add(RESET_SLACK_MS)
}

/// How far under 1.0 a reading may land over a stored reading at the wall and still read the wall. A poll reads the
/// endpoint's whole percent and a head the utilization's float, so near a wall a head lands up to a point under the
/// poll's figure (0.96 against 0.97, 0.99 after 1.0) and can sit a hair under that point too (0.989 where the poll
/// read 1.0), which a one-point margin would read as a clear. Two points cover the head's point under the poll with
/// one point of room. It is a constant, measured on live samples.
pub const SPENT_MARGIN: f64 = 0.02;

/// How far a weekly window's reading has to fall under one reset to read as a used limit reset: a fall of more than
/// this many points, read in whole points since a poll reads the endpoint's whole percent. Live samples showed no other
/// weekly fall of more than 5 points under an unchanged reset. Where no parsed claim decides, the unused allowance
/// reads a drop's window cleared where the figure after stands under it.
pub const WINDOW_DROP_POINTS: i64 = 5;

/// How long a window's fall waits for the answer of its account's profile read before it is written with the pair
/// as it stands. Half the span over which the ledger joins a drop to a claim, so a drop that is written at the
/// wait's end still joins a claim used ahead of the fall.
pub const DROP_WAIT_MS: i64 = HOUR_MS / 2;
// A fall's first reading has waited 0 ms and holds no answer yet, so a positive wait keeps it from writing at once.
const _: () = assert!(DROP_WAIT_MS > 0);

/// A utilization in whole points. Two figures rounded to the hundredth and then subtracted as floats can read 0.55 to
/// 0.50 as more than 0.05.
pub fn whole_points(utilization: f64) -> i64 {
    (utilization * 100.0).round() as i64
}

/// The figure a weekly window fell from under one reset, kept for the poll that dates the drop: the stored reading's
/// utilization, its reset and its pair.
struct PendingDrop {
    utilization_before: f64,
    reset: i64,
    plan: Option<String>,
    tier: Option<String>,
    /// The routing clock at the fall's first reading, from which `DROP_WAIT_MS` counts.
    first_seen_at: i64,
    /// Whether a read of the account's profile that left at or behind the fall's first reading answered.
    answered: bool,
}

/// Whether one side of a pair, the plan or the tier, changed between two readings: both name it and the two differ. A
/// reading that landed before the account's first profile read names neither side, so a side that either reading does
/// not name reads as unchanged.
fn side_changed(before: Option<&str>, after: Option<&str>) -> bool {
    matches!((before, after), (Some(before), Some(after)) if before != after)
}

/// The words a pin event's kind is named by, in a decision record's `pin_events` and in the ledger's events table
/// alike, so the console reads one vocabulary in both.
pub const PIN_CREATED: &str = "pin_created";
pub const PIN_EXPIRED: &str = "pin_expired";
pub const PIN_MIGRATED: &str = "pin_migrated";

#[derive(Clone, Debug, PartialEq)]
pub enum RouterEvent {
    CooldownCleared {
        account_id: String,
        scope: CooldownScope,
        /// What released the row: `admin`, `expired`, or `recovered`.
        cause: &'static str,
        at: i64,
    },
    CooldownSet {
        account_id: String,
        scope: CooldownScope,
        until: i64,
        reason: String,
        window: String,
        source_request_id: Option<String>,
        at: i64,
    },
    /// A shedding mark left a pin: the heal check found the window back at its test's line at the pin's request
    /// (`healed`, with the healing projection, and with the stretch and the threshold where a 5-hour mark healed on its
    /// stretch, else the `limit` the projection read at or under) or found that no test reads the window on the
    /// account any more (`healed` with no figure), the pin moved off the account the mark was made on (`moved`), or the
    /// pin was released, expired or lost a rekey's merge without a move, or asked while its pool's load shedding was
    /// off (`released`). `account_id` is the account the pin sat on when the mark cleared.
    MarkCleared {
        account_id: String,
        pin: PinKey,
        reason: &'static str,
        marked_at: i64,
        marked_on: String,
        marked_window: String,
        projection: Option<f64>,
        stretch_ms: Option<i64>,
        threshold_ms: Option<i64>,
        /// The line the healing projection read at or under, on a mark the projection healed: 1.0 where the heal's
        /// horizon was bound to the wall, the window's ceiling where it was bound to the span or where the stretch
        /// test's projection of a 5-hour mark read at or under it. `None` where the heal read the stretch, whose
        /// figures `stretch_ms` and `threshold_ms` carry, where no test reads the window on the account any more, and
        /// under `moved` and `released`.
        limit: Option<f64>,
        /// The pool the event's key ran in: the pool of the decision's request for an event of a selection, else the
        /// pool the snapshot in force names for the key, `None` for a key the snapshot no longer holds.
        pool_id: Option<String>,
        at: i64,
    },
    OverageEnded {
        account_id: String,
        since: Option<i64>,
        at: i64,
    },
    OverageStarted {
        account_id: String,
        at: i64,
    },
    PinCreated {
        pin: PinKey,
        account_id: String,
        epoch: u64,
        /// The pool the event's key ran in: the pool of the decision's request for an event of a selection, else the
        /// pool the snapshot in force names for the key, `None` for a key the snapshot no longer holds.
        pool_id: Option<String>,
        at: i64,
        /// The placed row's flag: true where a request of a class outside the refreshing classes placed the pin.
        auxiliary_only: bool,
    },
    PinExpired {
        pin: PinKey,
        account_id: String,
        /// What the selection found against the account, in its own order (see `release_reasons`), or
        /// `client_error` alone for a pin the relay released after the request that created it failed.
        reasons: Vec<&'static str>,
        /// The pool the event's key ran in: the pool of the decision's request for an event of a selection, else the
        /// pool the snapshot in force names for the key, `None` for a key the snapshot no longer holds.
        pool_id: Option<String>,
        at: i64,
    },
    PinMigrated {
        pin: PinKey,
        from_account: String,
        to_account: String,
        epoch: u64,
        reason: String,
        /// What the selection found against the account a replaced pin left, the whole list in the order `pin_expired`
        /// writes it, and `deleted` alone on the landing of a session whose account the purge found deleted. Empty on
        /// a rule's move and on a failover's landing, so a reader tells a replaced pin's `cooldown`, `overage` or
        /// `spent` from the rule or the failover of the same word.
        reasons: Vec<&'static str>,
        /// The destination's fit as the move read it: the word (`ending`, `fits`, `least_bad`, `rewrite_only` or
        /// `spent`), the runway on the binding window (`None` for an unbounded one) and that window. Where the
        /// placement's ladder read the fit, a `least_bad` destination states its runway to 1.0, which its rung ranks
        /// by, an `ending` one and a `spent` one, which holds no allowance, state no runway and no window, and every
        /// other fit its runway to the ceiling.
        fit: Option<&'static str>,
        runway_ms: Option<i64>,
        binding: Option<String>,
        /// Why a failover moved the session, `None` for a rule's move, for a replaced pin's move and for a failover
        /// the relay sent with neither a cooldown nor a mark.
        cause: Option<MoveCause>,
        /// The pool the event's key ran in: the pool of the decision's request for an event of a selection, else the
        /// pool the snapshot in force names for the key, `None` for a key the snapshot no longer holds.
        pool_id: Option<String>,
        at: i64,
        /// The placed row's flag, as on `PinCreated`.
        auxiliary_only: bool,
    },
    /// A reservation left the account's prediction without the usage that would have replaced it: the request
    /// ended without a committed usage (`cause` the relay's word for how), or the purge gave up on it (`timeout`).
    /// `shares` is the rewrite the booking carried per plan window, `age_ms` how long it stood.
    ReservationExpired {
        account_id: String,
        request_id: String,
        attempt: u32,
        cause: &'static str,
        shares: BTreeMap<String, f64>,
        age_ms: i64,
        at: i64,
    },
    /// One decision as the engine made it. The ledger stores the summary as the list row and the record as the
    /// frame. Shared so the enum stays the size of its other variants on the broadcast, and so a receive clones a
    /// pointer where a box would clone the decision.
    Decision {
        summary: Arc<DecisionSummary>,
        record: Arc<DecisionRecord>,
        at: i64,
    },
    /// The cache-map rows a completed answer wrote, for the `cache_map` column of the decision that selected it:
    /// `seq` names that decision, `attempt` the wire attempt that completed (the decision's own, or a later pass of
    /// a retry in place, the refresh ladder or the strip retry).
    CacheMapWritten {
        request_id: String,
        seq: u32,
        attempt: u32,
        entries: Vec<CacheMapEntry>,
        at: i64,
    },
    /// A shedding round that ran on `account_id` for a request of `pool_id`: the projection that fired it, on the first
    /// plan window whose projection at its horizon read over the ceiling, the round's unit, its pins in the round's
    /// order and the marks it made.
    SheddingRound {
        account_id: String,
        pool_id: String,
        request_id: String,
        pin: PinKey,
        /// Boxed: the round's facts carry every pin of the round, and the broadcast copies the enum whole.
        round: Box<ShedRoundFacts>,
        at: i64,
    },
    /// The account's factor on the pool read under 1 for the first time since the span last closed: the read's
    /// factor, stretch and threshold, its demand in share of the 5-hour window per hour and the window's reset. A dip
    /// back under 1 inside the safety wait continues the open span and announces nothing.
    SlowDownStarted {
        account_id: String,
        pool_id: String,
        factor: f64,
        stretch_ms: i64,
        threshold_ms: i64,
        demand: f64,
        reset: Option<i64>,
        at: i64,
    },
    /// The factor read 1 for the safety wait, the window's reset cleared the entry, the purge dropped it, or a clean
    /// poll dropped it with the 5-hour window, announced at that poll: the span from `since` to the instant the factor
    /// returned to 1, to the passed reset of the window it slowed for where the reset cleared the entry, or to the
    /// entry's last read where the purge or the poll dropped the entry before either, with the lowest factor read in
    /// it, the time its new holds waited and the count of those holds.
    SlowDownEnded {
        account_id: String,
        pool_id: String,
        since: i64,
        duration_ms: i64,
        factor_min: f64,
        held_ms: i64,
        /// The count of the span's holds, the waits `held_ms` sums. A request that joined a standing wait counts with
        /// the hold it joined.
        holds: u64,
        at: i64,
    },
    /// The credits read answered differently before and after a credits reading landed: `blocked_before` as the
    /// selector read the held state at the fold's clock, `blocked_after` the reading's own `blocked()`.
    FastCreditsChanged {
        account_id: String,
        before: Option<CreditsState>,
        after: CreditsState,
        blocked_before: Option<String>,
        blocked_after: Option<String>,
        at: i64,
    },
    /// A plan window's stored reading moved to 1.0 or above from under it.
    WindowSpent {
        account_id: String,
        window: String,
        utilization: f64,
        reset: Option<i64>,
        source: WindowSource,
        source_request_id: Option<String>,
        at: i64,
    },
    /// A plan window read under 1.0 after a reading at 1.0 or above, or after a wall the prediction announced, under
    /// the same reset: the figure before, the stored reading's or the prediction's, the reading after and the
    /// unchanged reset, nothing of why, since a reset grant and an upstream correction read alike and the router
    /// infers no cause.
    WindowCleared {
        account_id: String,
        window: String,
        utilization_before: f64,
        utilization: f64,
        reset: Option<i64>,
        source: WindowSource,
        source_request_id: Option<String>,
        at: i64,
    },
    /// A weekly window fell by more than `WINDOW_DROP_POINTS` under the stored reading's reset, the trace a used limit
    /// reset or a plan change leaves: the stored figure before, the figure of the poll that writes the event, the
    /// unchanged reset and the stored reading's plan and tier. The fall's first reading asks for a read of the
    /// account's profile, and the first poll behind that read's answer writes and dates the event, or, where no read
    /// answers, the first poll `DROP_WAIT_MS` or more behind the first reading. A head after a use reads 0.00 before
    /// the upstream's own figure settles, and the answer is what tells whether the pair changed.
    WindowDropped {
        account_id: String,
        window: String,
        utilization_before: f64,
        utilization: f64,
        reset: i64,
        plan: Option<String>,
        tier: Option<String>,
        /// Whether the plan or the tier of the reading that writes the event differs from the pair before the fall. A
        /// side that either reading does not name counts as unchanged.
        pair_changed: bool,
        /// The instant of the first reading that showed the fall, which the unused allowance joins a used claim by.
        fell_at: i64,
        at: i64,
    },
    /// A window's reset passed: the sample's own instant has passed it, within `RESET_SLACK_MS` where the sample names
    /// a later reset and outright where it names none (`observed` `sample`), or the purge tick found the clock past a
    /// stored reset with no newer sample (`clock`), once per account, window and reset. A sample taken more than
    /// `RESET_SLACK_MS` ahead of the stored reset that names a later one is a slide, as an idle account's 5-hour reset
    /// moves with every poll, and emits no reset event.
    WindowReset {
        account_id: String,
        window: String,
        utilization_before: f64,
        reset_at: i64,
        next_reset: Option<i64>,
        observed: &'static str,
        /// Announced by the first purge after the start, over a reading the router restored: the previous run may
        /// have announced it already, which the ledger decides from its own newest row.
        restored: bool,
        at: i64,
        /// The plan and the tier of the stored reading whose reset passed, never the account's pair at the emission, so
        /// a profile read between the reading and the reset leaves the old week under the pair it ran under.
        plan: Option<String>,
        tier: Option<String>,
    },
    /// The cache-map entries of one root on one account whose own cache lifetime ended, or that the purge removed
    /// while still warm, at the pool's affinity TTL or with their account, with the largest among them.
    /// `deepest.depth` is the ordinal the entry was written at, never the count of entries, and `deepest.written_at`
    /// is the entry's own write instant, never the tick's.
    WarmPrefixExpired {
        account_id: String,
        key_id: String,
        root: String,
        model: String,
        lane: String,
        entries: u32,
        deepest: ExpiredPrefix,
        cause: &'static str,
        /// The pool the event's key ran in: the pool of the decision's request for an event of a selection, else the
        /// pool the snapshot in force names for the key, `None` for a key the snapshot no longer holds.
        pool_id: Option<String>,
        at: i64,
    },
    /// A pool member entered its wind-down window at a tick.
    WindDownStarted {
        account_id: String,
        pool_id: String,
        ends_at: i64,
        wind_down_minutes: u32,
        end_source: &'static str,
        /// Announced by the first purge after the start, which finds every member already inside its window: the
        /// previous run may have announced it already, which the ledger decides from its own newest row.
        restored: bool,
        at: i64,
    },
    /// The writer reported an `AccountState` row its write moved to another state: the state written, the row's
    /// identity after the write (its incarnation and the revision the write bumped, `AccountRow.revision`), and the
    /// cause the fenced write stored with the state, the word the mirror's tick reads off the row. The mirror
    /// reconciles on the identity, so a transition it observed through the registry already, or a newer one, drops
    /// this event.
    AccountStateChanged {
        account_id: String,
        to: AccountState,
        incarnation: u64,
        revision: u64,
        cause: StateCause,
        detail: Option<String>,
        at: i64,
    },
}

impl RouterEvent {
    fn pin_created(key: &PinKey, row: &PinRow, pool_id: Option<String>, at: i64) -> RouterEvent {
        RouterEvent::PinCreated {
            pin: key.clone(),
            account_id: row.account_id.clone(),
            epoch: row.epoch,
            pool_id,
            at,
            auxiliary_only: row.auxiliary_only,
        }
    }

    fn pin_expired(
        key: &PinKey,
        account_id: &str,
        reasons: Vec<&'static str>,
        pool_id: Option<String>,
        at: i64,
    ) -> RouterEvent {
        RouterEvent::PinExpired {
            pin: key.clone(),
            account_id: account_id.to_string(),
            reasons,
            pool_id,
            at,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn pin_migrated(
        key: &PinKey,
        from_account: String,
        to: &PinRow,
        reason: &'static str,
        reasons: Vec<&'static str>,
        record: &DecisionRecord,
        cause: Option<MoveCause>,
        at: i64,
    ) -> RouterEvent {
        let (fit, runway_ms, binding) = destination_fit(record, &to.account_id);
        RouterEvent::PinMigrated {
            pin: key.clone(),
            from_account,
            to_account: to.account_id.clone(),
            epoch: to.epoch,
            reason: reason.into(),
            reasons,
            fit,
            runway_ms,
            binding,
            cause,
            pool_id: Some(record.request.pool_id.clone()),
            at,
            auxiliary_only: to.auxiliary_only,
        }
    }

    fn mark_cleared(
        account_id: String,
        pin: PinKey,
        facts: MarkClearedFacts,
        pool_id: Option<String>,
        at: i64,
    ) -> RouterEvent {
        let MarkClearedFacts {
            reason,
            marked_at,
            marked_on,
            marked_window,
            projection,
            stretch_ms,
            threshold_ms,
            limit,
        } = facts;
        RouterEvent::MarkCleared {
            account_id,
            pin,
            reason,
            marked_at,
            marked_on,
            marked_window,
            projection,
            stretch_ms,
            threshold_ms,
            limit,
            pool_id,
            at,
        }
    }
}

#[derive(Clone, Debug)]
pub struct RouterConfig {
    /// The meter's peak band at a renewal's instant: a pin's banded copy folds its tokens times it, the plain
    /// copy does not.
    pub band: BandWeight,
    /// Dates an overage whose evidence names no reset in a projections answer, in the pins' standing and in the probe
    /// holds, as a selection's request carries its own copy: the configuration's `routing.cooldown_fallback_seconds`.
    pub cooldown_fallback: Duration,
    /// The wait before a `funding_required` account is tried again: the shorter of five minutes and the model
    /// rejection interval, which the router computes from its configuration.
    pub funding_retry: Duration,
    /// Whether the loop skips the purge tick until `RouterHandle::release_purge`, so the first purge runs at the
    /// first tick after the release: the tick that came due meanwhile, at once. The interval's first tick fires at
    /// once, before the spawner can subscribe to the broadcast, and the first purge after a start announces the
    /// downtime's clock resets and wind-downs. The router's start holds it until the ledger subscribed and holds the
    /// start row.
    pub hold_first_purge: bool,
    pub purge_interval: Duration,
    /// The dollar table and the subscription cost model's 5-hour share tables per regime a reader prices each pin's
    /// row through, and the fast table it prices the pin's fast usage through. A renewal folds tokens and reads none of
    /// them. The task holds them because neither this crate nor the relay can see the ledger's tables.
    pub rates: BurnRates,
    /// The share of an account's windows a completed request consumed; the default prices nothing.
    pub share: SharePricer,
    pub touch_interval: Duration,
}

impl Default for RouterConfig {
    fn default() -> Self {
        RouterConfig {
            band: BandWeight::default(),
            cooldown_fallback: Duration::from_secs(60),
            funding_retry: Duration::from_secs(300),
            hold_first_purge: false,
            purge_interval: Duration::from_secs(60),
            rates: BurnRates::default(),
            share: SharePricer::default(),
            touch_interval: Duration::from_secs(60),
        }
    }
}

/// One plan window's share tables per regime, read once at start: the base table and one per regime the revision in
/// force names, with each listed entrypoint mapped to its regime's name.
#[derive(Clone, Debug, PartialEq)]
pub struct RegimeRates {
    pub base: RateTable,
    pub regimes: HashMap<String, RateTable>,
    pub entrypoints: HashMap<String, String>,
}

impl RegimeRates {
    /// The unit table as the base and no regime, so every entrypoint reads a token count.
    pub fn unit() -> RegimeRates {
        RegimeRates {
            base: RateTable::unit(),
            regimes: HashMap::new(),
            entrypoints: HashMap::new(),
        }
    }

    /// The regime's table for a listed entrypoint, the base table for `None` and for an unlisted one.
    pub fn for_entrypoint(&self, entrypoint: Option<&str>) -> &RateTable {
        entrypoint
            .and_then(|entrypoint| self.entrypoints.get(entrypoint))
            .and_then(|regime| self.regimes.get(regime))
            .unwrap_or(&self.base)
    }
}

/// The four tables a reader prices a pin's burn through: dollars per token, the subscription cost model's 5-hour and
/// 7-day shares on its anchor tier per token for the pin's row under the pin's regime, and dollars per token at the
/// fast cells for the pin's fast usage. All four default to the unit tables, so a burn read through the default is a
/// token count.
#[derive(Clone, Debug, PartialEq)]
pub struct BurnRates {
    pub dollars: RateTable,
    /// The 5-hour share per token of the pin's row under its regime, the table `price_pin` reads under `WindowShare` on
    /// `five_hour`. The router's own burn reads price in dollars alone, so the admin's Sessions pricing is the reader in
    /// production, while the fit and the pace read the per-window map.
    pub five_hour: RegimeRates,
    /// The 7-day share per token under the same regimes, the table a reader prices an account's burn on where its
    /// window set lacks the 5-hour window, and the table the Pro-week figure of every pin's burn reads.
    pub seven_day: RegimeRates,
    /// Dollars per token at the fast cells, the table a pin's fast usage prices through. A row without fast cells
    /// carries its own standard and long-context rates here, as the ledger builds it, so a fast answer on such a
    /// row prices at the set its prompt selects, as it does in the ledger.
    pub fast: RateTable,
}

impl Default for BurnRates {
    fn default() -> Self {
        BurnRates {
            dollars: RateTable::unit(),
            five_hour: RegimeRates::unit(),
            seven_day: RegimeRates::unit(),
            fast: RateTable::unit(),
        }
    }
}

impl BurnRates {
    /// One second of the pin's burn in `unit` on `window` (a plan window under `WindowShare`, ignored under `Usd`),
    /// with the fast usage read from the row's own `burn_fast` and the usage of the client's own classifier calls from
    /// the row's own `burn_unmetered`. Under `Usd` the row's plain copy at the set the pin's last prompt selects plus
    /// the fast usage through the fast table plus the unmetered usage through the dollar table at the set the last
    /// prompt selects, at the model the copy names (`burn_unmetered_model`), the pin's own for a copy that names none.
    /// On a row with fast cells the fast table carries them whatever the prompt, so a prompt that crosses the threshold
    /// reprices the ordinary usage alone, and on a row without them it carries the row's own sets, so the fast usage
    /// reprices with the row, as the ledger prices a fast answer there. Under `WindowShare` one copy alone, the banded
    /// one on `five_hour` and the plain one on every other window, through the table of the window it prices on under
    /// the pin's regime: fast usage draws usage credits and a classifier call takes no share of a plan window, so
    /// neither reaches the plan's figure, while an account in overage or on an API key pays the dollars of both. `None`
    /// where a type the pin burns has no rate.
    pub fn price_pin(&self, unit: BurnUnit, pin: &PinRow, window: &str) -> Option<f64> {
        match unit {
            BurnUnit::Usd => self.price_usd(pin, RateTable::price_burn),
            BurnUnit::WindowShare => {
                // The band weighs the 5-hour window alone, and the meter charged the banded copy there. On a model
                // week the 7-day table answers the pin's Pro-week figure, without the week's factor, since no caller
                // asks for the week's own share.
                let (rates, burn) = if window == FIVE_HOUR {
                    (&self.five_hour, &pin.burn_banded)
                } else {
                    (&self.seven_day, &pin.burn)
                };
                rates.for_entrypoint(pin.entrypoint.as_deref()).price_burn(
                    &pin.model,
                    burn,
                    pin.last_input_tokens,
                )
            }
        }
    }

    /// The dollar sum of `price_pin`, with each copy priced through `price`, the lookup rule of its table.
    fn price_usd(
        &self,
        pin: &PinRow,
        price: fn(&RateTable, &str, &PinBurn, u64) -> Option<f64>,
    ) -> Option<f64> {
        let prompt = pin.last_input_tokens;
        let classifier = pin.burn_unmetered_model.as_deref().unwrap_or(&pin.model);
        Some(
            price(&self.dollars, &pin.model, &pin.burn, prompt)?
                + price(&self.fast, &pin.model, &pin.burn_fast, prompt)?
                + price(&self.dollars, classifier, &pin.burn_unmetered, prompt)?,
        )
    }

    /// The pin's plan copy (`PinRow.burn`) per second in dollars at the set its last prompt selects, read off the
    /// dollar table's rows alone: `None` for a model the table lists no row for and where a type the copy burns has
    /// no rate. The table's fallback prices an unlisted model for the shedding order and never for a reader that
    /// shows a price.
    pub fn price_plan_usd(&self, pin: &PinRow) -> Option<f64> {
        self.dollars
            .price_listed_burn(&pin.model, &pin.burn, pin.last_input_tokens)
    }

    /// One second of a pin billed in dollars, read off the rows alone: `None` where the list lacks the pin's model or
    /// the one of its classifier copy. `price_pin` prices such a model at the dearest rates, for the shedding order
    /// alone.
    pub fn price_listed_pin(&self, pin: &PinRow) -> Option<f64> {
        self.price_usd(pin, RateTable::price_listed_burn)
    }
}

/// The weight the meter puts on a charge landing on a window at an instant, read under the regime of the request's
/// entrypoint (the base one for `None`), since each regime carries its own band factor. The ledger's peak band decides
/// it, and this crate cannot name the ledger's table, so the band arrives as a function. The default weighs every
/// instant 1.
#[derive(Clone)]
pub struct BandWeight(Arc<Weigh>);

type Weigh = dyn Fn(&str, Option<&str>, i64) -> f64 + Send + Sync;

impl BandWeight {
    pub fn new(
        weigh: impl Fn(&str, Option<&str>, i64) -> f64 + Send + Sync + 'static,
    ) -> BandWeight {
        BandWeight(Arc::new(weigh))
    }

    pub fn at(&self, window: &str, entrypoint: Option<&str>, at: i64) -> f64 {
        (self.0)(window, entrypoint, at)
    }
}

impl Default for BandWeight {
    fn default() -> BandWeight {
        BandWeight::new(|_, _, _| 1.0)
    }
}

impl std::fmt::Debug for BandWeight {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BandWeight")
    }
}

pub struct SelectAnswer {
    pub result: SelectResult,
    pub cancel: CancellationToken,
    /// The selected account's in-flight ticket, taken where the selection read the count, for the request's
    /// first wire attempt on it; `None` for any other answer.
    pub ticket: Option<AccountTicket>,
    /// The funding ordinal the claim answered for a `funding_required` account's attempt, `None` for any other.
    pub funding_ordinal: Option<u64>,
}

/// What a renewal's stream end ended, which `Report::PinRenewed` carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenewalEnd {
    /// No turn: a compaction call whose answer did not end whole with a stop reason, an auxiliary call or a keepalive
    /// probe.
    NoTurn,
    /// A `main` or `subagent` turn, whose stream's end is the end of the agent's turn that `latest_turn_pin` answers.
    Turn,
    /// A subagent's turn whose answer stopped with `end_turn`: the turn ended and its agent with it.
    AgentEnded,
    /// A compaction call whose answer ended whole with a stop reason, which marks the pin for the agent's next turn.
    Compacted,
}

/// The three generations that an attempt ran under, which fence its reports against a later holder of the id, a later
/// sign-in or a later credential.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Generations {
    pub incarnation: u64,
    pub lifecycle: u64,
    pub credential: u64,
}

/// Every report that names an account names its holder too: an id is reusable, and a report whose
/// incarnation is not the snapshot account's changes neither memory nor the store.
#[derive(Clone, Debug)]
pub enum Report {
    AccountState {
        account_id: String,
        state: AccountState,
        generations: Generations,
        /// Who moved the state, named at the relay's mark site. The fenced write stores it with the state and the
        /// event a moved row emits carries it.
        cause: StateCause,
        /// The upstream error's message where the verdict read one.
        detail: Option<String>,
        /// The funding ordinal the attempt was dispatched under, on a funding retry's success alone. An attempt
        /// dispatched under an older mark than the account's newest says nothing about the balance that mark's refusal
        /// found, so its success clears nothing.
        dispatched_ordinal: Option<u64>,
    },
    /// The ledger's standing: `degraded` from a failed batch until one lands and the spend is read again. A replacing
    /// reading.
    Accounting {
        degraded: bool,
    },
    Affinity(AffinityReport),
    /// The companion reported the agent released.
    AgentEnded {
        key_id: String,
        session_id: String,
        agent_id: String,
    },
    Cooldown {
        account_id: String,
        row: CooldownRow,
        /// The spend share that the refusal's own response named (`anthropic-ratelimit-unified-overage-utilization`),
        /// `None` where it named none. A seat's row of a refusal at the cap keeps it in place of the state's share at
        /// the row's date.
        refused_share: Option<f64>,
        pin: Option<PinRef>,
        generations: Generations,
    },
    /// The poll's newest extra-usage state of an account, which decides fast eligibility.
    Credits {
        account_id: String,
        state: CreditsState,
        incarnation: u64,
    },
    /// A request that ended without a committed usage, sent once by the relay's end guard, which belongs to the
    /// request across its wire attempts: the booking under `request_id` leaves the destination's prediction, and a
    /// request that holds none changes nothing. `attempt` is the wire attempt that ended, a fact for the event.
    /// `cause` is `canceled`, `exhausted`, `refused` or `transport_error`.
    Ended {
        request_id: String,
        attempt: u32,
        at: i64,
        cause: &'static str,
    },
    /// A leg's answer is known: its head came, the pre-commit hold ended without one, or the leg ended before
    /// either. The mark the moved pin's next requests wait on clears where it names `request_id` at `attempt`. A
    /// control fact, never coalesced.
    Head {
        request_id: String,
        attempt: u32,
        at: i64,
    },
    /// The keepalive stopped the agent's probes at a ceiling of its pool's policy (`stopped`), or a `horizon` hold
    /// lifted while the entry was warm and the probes go on.
    KeepaliveStop {
        key_id: String,
        session_id: String,
        agent_id: String,
        stopped: bool,
    },
    /// The ledger's latest read of a pool member's spend, replacing every row it names.
    MemberSpend(Vec<MemberSpend>),
    /// The organization that an upstream answer named for the account on a leg, under the incarnation that the leg
    /// was sent to. The value is a UUID: the relay sends no other. The relay sends it from an answer's head where the
    /// value differs from what its snapshot answers for the account, and the loop compares again against its own. A
    /// control fact, never coalesced.
    Organization {
        account_id: String,
        incarnation: u64,
        organization: String,
    },
    Overage {
        account_id: String,
        evidence: OverageEvidence,
        incarnation: u64,
    },
    /// A failover without a cooldown ended the pin. `mark` is the state the verdict marks the account with and who
    /// moved it, `None` for a failover that marks nothing (a 401 whose refresh failed without marking the account).
    PinInvalidated {
        account_id: String,
        pin: PinRef,
        mark: Option<(AccountState, StateCause)>,
        generations: Generations,
    },
    /// A pin the relay releases because the request that created it ended in a client error. The release keeps a
    /// lapsed agent's record of the row, so the session's next request is placed from that record and not moved.
    PinReleased {
        pin: PinRef,
        generations: Generations,
    },
    PinRenewed {
        pin: PinRef,
        now: i64,
        /// The attempt's usage, `None` for an attempt that answered none; never folded for a probe.
        usage: Option<PinUsage>,
        /// Whether a keepalive probe renewed the pin, rather than the client's own request.
        keepalive: bool,
        /// The cache TTL the relay resolved for the attempt: the policy's rewrite, else the client's marker.
        cache_ttl_ms: i64,
        /// The answer reported `usage.speed` `fast`.
        fast: bool,
        /// What the stream's end ended, as the relay read it from the request's class, the answer's stop reason,
        /// whether the answer ended whole and whether a keepalive probe sent the request.
        turn_end: RenewalEnd,
        /// The answer's `output_tokens_details.thinking_tokens`, `None` where it reported none.
        thinking_tokens: Option<u64>,
        /// The blocks the answer dropped per `<type>.<reason>` key, `None` where the answer held no such member.
        input_transformations: Option<BTreeMap<String, DroppedBlocks>>,
    },
    Sample {
        account_id: String,
        sample: UtilizationSample,
        incarnation: u64,
        /// The request whose response head carried the reading, or `None` for the usage poll's.
        source_request_id: Option<String>,
    },
    /// A head on a usage-based account: the overage family read as the spend window's share and reset, no overage
    /// evidence. Coalesced per account, holder and the members the head names.
    SpendHead {
        account_id: String,
        /// `anthropic-ratelimit-unified-overage-utilization`, a fraction.
        utilization: Option<f64>,
        /// `anthropic-ratelimit-unified-overage-reset`, epoch milliseconds.
        reset: Option<i64>,
        observed_at: i64,
        incarnation: u64,
    },
    /// A finished inference or probe answer's typed tokens on the account that served it, pinned or not: what the
    /// prediction adds to the account's last reading until the next one lands.
    Usage {
        account_id: String,
        at: i64,
        canonical_model: String,
        incarnation: u64,
        usage: PinUsage,
        /// The answer reported `usage.speed` `fast`.
        fast: bool,
        /// The client's classifier call's charge and judged pin (`Selection::judged`), `None` for every other request.
        /// A charge of `On`, the call on the account and incarnation its judged turn ended on, charges no plan window,
        /// so the report only releases its booking, and the upstream charges a call answered `Off` as any call. The
        /// call's tokens fold into the pin's classifier copy where the pin still stands under its epoch on the account
        /// and incarnation the call ran on.
        judged: Option<Judged>,
        /// The request whose booking the usage releases before it charges, and the wire attempt that answered.
        request_id: String,
        attempt: u32,
        /// The request's entrypoint as the identity read it, what the charge prices under: `None` for a client that
        /// is not Claude Code, which prices at the base regime.
        entrypoint: Option<String>,
    },
}

/// A mark the credential manager answered, a refresh's, a refused replay's or a usage 401's, as the routing hears it:
/// no upstream detail, and no funding ordinal, which a funding retry's success alone carries.
impl From<&LandedMark> for Report {
    fn from(mark: &LandedMark) -> Report {
        Report::AccountState {
            account_id: mark.account_id.clone(),
            state: mark.state,
            generations: Generations {
                incarnation: mark.incarnation,
                lifecycle: mark.lifecycle_generation,
                credential: mark.credential_generation,
            },
            cause: mark.cause,
            detail: None,
            dispatched_ordinal: None,
        }
    }
}

impl Report {
    /// Every kind, alphabetical, so a reader sees the whole set at zero.
    pub const KINDS: &'static [&'static str] = &[
        "account_state",
        "accounting",
        "affinity",
        "agent_ended",
        "cooldown",
        "credits",
        "ended",
        "head",
        "keepalive_stop",
        "member_spend",
        "organization",
        "overage",
        "pin_invalidated",
        "pin_released",
        "pin_renewed",
        "sample",
        "spend_head",
        "usage",
    ];

    /// The kind's name, the label of its drop counter.
    pub fn kind(&self) -> &'static str {
        // No wildcard, so a new variant fails to compile until it is named here; `sent` expects the name in `KINDS`.
        match self {
            Report::AccountState { .. } => "account_state",
            Report::Accounting { .. } => "accounting",
            Report::Affinity(_) => "affinity",
            Report::AgentEnded { .. } => "agent_ended",
            Report::Cooldown { .. } => "cooldown",
            Report::Credits { .. } => "credits",
            Report::Ended { .. } => "ended",
            Report::Head { .. } => "head",
            Report::KeepaliveStop { .. } => "keepalive_stop",
            Report::MemberSpend(_) => "member_spend",
            Report::Organization { .. } => "organization",
            Report::Overage { .. } => "overage",
            Report::PinInvalidated { .. } => "pin_invalidated",
            Report::PinReleased { .. } => "pin_released",
            Report::PinRenewed { .. } => "pin_renewed",
            Report::Sample { .. } => "sample",
            Report::SpendHead { .. } => "spend_head",
            Report::Usage { .. } => "usage",
        }
    }
}

/// The key a replacing reading replaces under: the newest reading per key is the one that lands.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum CoalesceKey {
    Accounting,
    AccountState {
        account_id: String,
        incarnation: u64,
    },
    Credits {
        account_id: String,
        incarnation: u64,
    },
    MemberSpend,
    Overage {
        account_id: String,
        incarnation: u64,
    },
    /// The window set, sorted, and the source: a head over the plan windows and a poll over the same ones hold two
    /// slots, since a head folded over a pending poll would lose the set the poll settles, and the `BTreeMap` drains
    /// the head first.
    Sample {
        account_id: String,
        incarnation: u64,
        windows: Vec<String>,
        poll: bool,
    },
    /// The members the head names, so a head that names the reset alone never replaces one that carries a share:
    /// each header is its own reading, which the fold's own age tests order.
    SpendHead {
        account_id: String,
        incarnation: u64,
        share: bool,
        reset: bool,
    },
}

/// The replacing readings the loop drains at the top of every turn, in key order, and how far the shutdown has
/// gone; both under one lock, so a reading is either taken by a drain or counted as dropped, never both.
type Pending = Arc<Mutex<PendingReadings>>;

#[derive(Default)]
struct PendingReadings {
    readings: BTreeMap<CoalesceKey, Report>,
    mailbox: Mailbox,
}

/// Where the shutdown stands for a replacing reading. `Closing` runs from the mailbox's close to the final drain,
/// which takes the map whole, so a reading inserted then needs no marker and lands; past that drain the mailbox is
/// `Closed` and a reading lands nowhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Mailbox {
    #[default]
    Open,
    Closing,
    Closed,
}

const PENDING_POISONED: &str = "pending readings lock poisoned";

impl Report {
    /// The key a replacing reading waits under in the pending map; `None` for a control fact, which takes a
    /// mailbox slot of its own.
    fn coalesce_key(&self) -> Option<CoalesceKey> {
        // No wildcard, so a new variant fails to compile until it is placed on one side.
        match self {
            Report::AccountState {
                account_id,
                generations,
                ..
            } => Some(CoalesceKey::AccountState {
                account_id: account_id.clone(),
                incarnation: generations.incarnation,
            }),
            Report::Accounting { .. } => Some(CoalesceKey::Accounting),
            Report::Credits {
                account_id,
                incarnation,
                ..
            } => Some(CoalesceKey::Credits {
                account_id: account_id.clone(),
                incarnation: *incarnation,
            }),
            Report::MemberSpend(_) => Some(CoalesceKey::MemberSpend),
            Report::Overage {
                account_id,
                incarnation,
                ..
            } => Some(CoalesceKey::Overage {
                account_id: account_id.clone(),
                incarnation: *incarnation,
            }),
            Report::Sample {
                account_id,
                sample,
                incarnation,
                ..
            } => Some(CoalesceKey::Sample {
                account_id: account_id.clone(),
                incarnation: *incarnation,
                windows: sample.windows.keys().cloned().collect(),
                poll: sample.poll,
            }),
            Report::SpendHead {
                account_id,
                utilization,
                reset,
                incarnation,
                ..
            } => Some(CoalesceKey::SpendHead {
                account_id: account_id.clone(),
                incarnation: *incarnation,
                share: utilization.is_some(),
                reset: reset.is_some(),
            }),
            Report::Affinity(_)
            | Report::AgentEnded { .. }
            | Report::Cooldown { .. }
            | Report::Ended { .. }
            | Report::Head { .. }
            | Report::KeepaliveStop { .. }
            | Report::Organization { .. }
            | Report::PinInvalidated { .. }
            | Report::PinReleased { .. }
            | Report::PinRenewed { .. }
            | Report::Usage { .. } => None,
        }
    }

    /// Folds `self` into the reading pending under the same key: the evidence's own age decides, never the
    /// arrival order, since the loop may be parked while a newer reading and then an older one arrive. Two overage
    /// readings of one account folded within one loop turn reach the loop as the newer alone, so an episode that
    /// began and ended between them never reaches the event log or the hourly `overage_seconds`, and two episodes
    /// either side of a gap can read as one.
    fn merge_into(self, pending: &mut Report) {
        let replaces = match (&self, &*pending) {
            // Two samples under one key read the same windows from the same source, so the sample's own age speaks for
            // each of them.
            (Report::Sample { sample, .. }, Report::Sample { sample: held, .. }) => {
                sample.observed_at >= held.observed_at
            }
            // A reconnect restarts the credential generation at 1 under a new lifecycle, so the lifecycle is read
            // first, and under one lifecycle a stale credential's verdict never replaces a current one's. A refusal
            // held under the same generations is stamped when the loop drains it, after any retry already queued
            // beside it went out, so that retry's success clears nothing and never replaces it. A leg that met the
            // credential cache's refusal repeats, with no sentence, the mark that the relay reports with the upstream's
            // words, and the store keeps the sentence of a state's first write alone, so the repeat leaves the words.
            (
                Report::AccountState {
                    state,
                    generations,
                    cause,
                    detail,
                    dispatched_ordinal,
                    ..
                },
                Report::AccountState {
                    state: held_state,
                    generations: held,
                    cause: held_cause,
                    detail: held_detail,
                    ..
                },
            ) => {
                let generations = (generations.lifecycle, generations.credential);
                let held_generations = (held.lifecycle, held.credential);
                let stale_retry = generations == held_generations
                    && *held_state == AccountState::FundingRequired
                    && *state != AccountState::FundingRequired
                    && dispatched_ordinal.is_some();
                let bare_repeat = (generations, state, cause)
                    == (held_generations, held_state, held_cause)
                    && detail.is_none()
                    && held_detail.is_some();
                !stale_retry && !bare_repeat && generations >= held_generations
            }
            (Report::Credits { state, .. }, Report::Credits { state: held, .. }) => {
                state.observed_at >= held.observed_at
            }
            (Report::Overage { evidence, .. }, Report::Overage { evidence: held, .. }) => {
                evidence.observed_at >= held.observed_at
            }
            (
                Report::SpendHead { observed_at, .. },
                Report::SpendHead {
                    observed_at: held, ..
                },
            ) => observed_at >= held,
            // One sequential producer, the ledger writer, sends both, so the later arrival is the later reading.
            (Report::Accounting { .. }, Report::Accounting { .. })
            | (Report::MemberSpend(_), Report::MemberSpend(_)) => true,
            (incoming, held) => unreachable!(
                "a key names one kind, yet a `{}` reading met a pending `{}`",
                incoming.kind(),
                held.kind()
            ),
        };
        if replaces {
            *pending = self;
        } else {
            tracing::debug!(
                kind = self.kind(),
                "a reading older than the one pending under its key is dropped"
            );
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the router task has stopped")]
pub struct RouterGone;

#[derive(Debug, thiserror::Error)]
pub enum ReloadError {
    #[error(transparent)]
    Gone(#[from] RouterGone),
    #[error("the registry could not be loaded: {0}")]
    Load(String),
}

enum Command {
    Canonicals {
        models: Vec<String>,
        reply: oneshot::Sender<Vec<String>>,
    },
    ClearCooldown {
        account_id: String,
        scope: CooldownScope,
        reply: oneshot::Sender<bool>,
    },
    /// A replacing reading landed in the pending map; the loop drains the map on every turn whether or not the
    /// marker reached it.
    Coalesced,
    Cooldowns {
        reply: oneshot::Sender<Vec<CooldownRow>>,
    },
    FundingRetries {
        reply: oneshot::Sender<Vec<(String, i64)>>,
    },
    MemberSpends {
        reply: oneshot::Sender<Vec<MemberSpend>>,
    },
    Overages {
        reply: oneshot::Sender<Vec<(String, OverageEvidence)>>,
    },
    Pins {
        reply: oneshot::Sender<Vec<PinRow>>,
    },
    PinsByPool {
        reply: oneshot::Sender<Vec<(String, u64)>>,
    },
    PinsOf {
        keys: Vec<PinKey>,
        reply: oneshot::Sender<HashMap<PinKey, Holder>>,
    },
    PinsStanding {
        reply: oneshot::Sender<Vec<PinStanding>>,
    },
    PoolPinsStanding {
        pool_id: String,
        reply: oneshot::Sender<Vec<PinStanding>>,
    },
    ProbeHolds {
        reply: oneshot::Sender<ProbeHolds>,
    },
    ProfileAnswered {
        account_id: String,
        incarnation: u64,
        left_at: i64,
        reply: oneshot::Sender<()>,
    },
    Projections {
        pool_id: String,
        reply: oneshot::Sender<Vec<AccountProjection>>,
    },
    /// A request the relay refused before asking for a selection. The loop records it as the request's decision.
    RecordRefusal {
        request: RefusedRequest,
        refusal: RefusalFacts,
    },
    ReleasePurge,
    Reload {
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// The sequence number an affinity report took at enqueue, `None` for every other report.
    Report(Report, Option<u64>),
    #[cfg(any(test, feature = "debug-hooks"))]
    Park {
        release: oneshot::Receiver<()>,
        reply: oneshot::Sender<()>,
    },
    /// Stamps the 5-hour window of the projection test on the account.
    #[cfg(any(test, feature = "debug-hooks"))]
    StampProjectionOver {
        pool_id: String,
        account_id: String,
        at: i64,
        reset: Option<i64>,
        reply: oneshot::Sender<()>,
    },
    Resolve {
        spelling: String,
        dated_id: String,
        at: i64,
        reply: oneshot::Sender<()>,
    },
    Samples {
        reply: oneshot::Sender<Vec<(String, UtilizationSample)>>,
    },
    ReportedSamples {
        reply: oneshot::Sender<Vec<(String, UtilizationSample)>>,
    },
    SpendWindows {
        reply: oneshot::Sender<Vec<(String, SpendWindow)>>,
    },
    /// The funding marks a writer wake finished, sent ahead of the reload a landed one asks for.
    FundingWritten {
        rows: Vec<FundingWritten>,
    },
    /// The account-state rows a writer wake moved, sent ahead of the reload the move asks for.
    StateMoved {
        rows: Vec<MovedState>,
    },
    /// Boxed, since a failed-over request carries a whole pin row and the mailbox holds every command at the largest
    /// variant's size.
    Select {
        request: Box<SelectRequest>,
        reply: oneshot::Sender<SelectAnswer>,
    },
    SessionPinsStanding {
        key_id: String,
        key_generation: i64,
        session_id: String,
        reply: oneshot::Sender<Vec<PinStanding>>,
    },
    SessionStanding {
        key_id: String,
        key_generation: i64,
        session_id: String,
        reply: oneshot::Sender<SessionStanding>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
    /// A finished registry load, sent back by the task that ran it; the loop applies the swap.
    Swap {
        loaded: Result<(RegistryLoad, crate::CompiledGuardrails, [u8; 32]), String>,
        started_at: i64,
    },
    Touch {
        key_id: String,
        presented: Presented,
        rotated_at: Option<i64>,
    },
}

/// The sequence of affinity reports: assigned at enqueue under one lock with the send, so the order of the
/// numbers is the order of the queue; `applied` is the last one the task applied or passed over, published
/// for the relay's bounded wait.
#[derive(Default)]
struct ReportSequence {
    next: Mutex<u64>,
    applied: AtomicU64,
    applied_notify: Notify,
}

impl ReportSequence {
    fn publish(&self, seq: u64) {
        self.applied.store(seq, Ordering::Release);
        self.applied_notify.notify_waiters();
    }
}

/// The state writer's figures: the loop moves `deferred` and `degraded` and counts a batch into `depth`, the writer
/// counts it out and counts `failed_batches`.
#[derive(Default)]
struct WriterShared {
    deferred: AtomicUsize,
    degraded: AtomicBool,
    depth: AtomicUsize,
    failed_batches: AtomicU64,
}

/// What the routing task loaded from the registry at start, for the ledger's `router_started` row.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoadCounts {
    pub pins: usize,
    /// Accounts with a reading, whatever the number of windows each carries.
    pub windows: usize,
    pub affinity_entries: usize,
    /// Loaded pins whose mark stands: made on the account the pin sits on.
    pub shed_marks: usize,
    /// Round rows whose time lies past their pool's dwell at start, which the purge drops once no pool's dwell reads
    /// them.
    pub shed_rounds_stale: usize,
}

impl LoadCounts {
    fn of(load: &RoutingLoad, snapshot: &RegistrySnapshot, now: i64) -> LoadCounts {
        // A row of a pool the registry no longer holds has no dwell left to be read within.
        let within_dwell = |row: &ShedRoundRow| {
            snapshot
                .pool(&row.pool_id)
                .is_some_and(|pool| round_in_dwell(pool, row.round_at, now))
        };
        LoadCounts {
            pins: load.pins.len(),
            windows: load
                .windows
                .iter()
                .map(|row| row.account_id.as_str())
                .collect::<HashSet<_>>()
                .len(),
            affinity_entries: load.affinity.len(),
            shed_marks: load.pins.iter().filter(|pin| mark_holds(pin)).count(),
            shed_rounds_stale: load
                .shed_rounds
                .iter()
                .filter(|row| !within_dwell(row))
                .count(),
        }
    }
}

/// One account's projection per plan window, read under the state lock at one instant, its Pace score, and for each
/// regime the fit a fresh placement reads on it over the pool's fresh prior with the runway its rung ranks by, all with
/// the settings of the pool the ask named.
#[derive(Clone, Debug, PartialEq)]
pub struct AccountProjection {
    pub account_id: String,
    pub windows: BTreeMap<String, WindowProjection>,
    /// `pace_of`'s score whatever the account's kind: the spare rate on `seven_day` for an OAuth account, the
    /// remaining worst bucket for an api_key account (whose `windows` is empty).
    pub pace_score: f64,
    /// The share of the account's 7-day room `pace_of` holds back for the Fable week on `seven_day`, the figure
    /// `pace_score` subtracts, `None` where no reservation applies.
    pub fable_reservation: Option<f64>,
    /// The figure of the Fable line (`fable_figure`): the cost model's week factor of the Fable week times the Fable
    /// week left, whatever the pool's `protect_fable_allowance`. `None` for a paid source, an account with no Fable
    /// reading and under a cost model with no week factor.
    pub fable_line: Option<f64>,
    /// The line that `closed_at` names on the account for a request judged in `seven_day`, the request the fit reads,
    /// whatever `base_fit` words: a spent window reads `spent` there ahead of the line. `None` for an account open to
    /// that request, a paid source and an account with no prediction of a closing window.
    pub line: Option<Line>,
    /// The slow-down entry in force for the account at the ask's instant, read through `slow_down_in_force`: `None`
    /// where the pool's switch is off, the account is an api_key one, an untiered one or one with no 5-hour reading,
    /// the entry was read before its window's passed reset, or no pinned selection has read it since the last purge or
    /// restart.
    pub slow_down: Option<AccountSlowDown>,
    /// What the selector holds against the account for a request on no model in particular, with no account tried
    /// and the fast lane off, `None` where it would place on the account at the ask's instant.
    pub obstacle: Option<Obstacle>,
    /// The fit under the base regime, which prices each entrypoint that no named regime lists.
    pub base_fit: RegimeFit,
    /// One fit for each named regime of the cost revision in force at the projection's instant, by name.
    pub regime_fits: Vec<RegimeFit>,
    /// The member's budgets with the spend the ledger last reported over each, as a selection's facts list them.
    pub budget: Vec<BudgetFacts>,
}

impl AccountProjection {
    /// The entry of the regime that lists `entrypoint`, the base regime's for `None` and for an unlisted one.
    pub fn regime_fit(&self, entrypoint: Option<&str>) -> &RegimeFit {
        entrypoint
            .and_then(|entrypoint| {
                self.regime_fits
                    .iter()
                    .find(|entry| entry.entrypoints.iter().any(|listed| listed == entrypoint))
            })
            .unwrap_or(&self.base_fit)
    }
}

/// The fit a fresh placement reads on a member under one regime of the cost revision in force at the read's instant.
#[derive(Clone, Debug, PartialEq)]
pub struct RegimeFit {
    /// The regime's name, `None` for the base regime.
    pub regime: Option<String>,
    /// The entrypoints that the regime lists, empty for the base regime, which each other entrypoint reads.
    pub entrypoints: Vec<String>,
    /// The worst word over the member's shared plan windows, by the order `fits`, `rewrite_only`, `least_bad`,
    /// `ending`, `fable_reserved`, `at_ceiling`, `spent`, for a request that prices no rewrite on a model with no week
    /// of its own, its prior priced under the regime: `spent` where a shared window's prediction stands at 1.0 or past
    /// it, else `at_ceiling` where the 7-day window stands at the ceiling line, else `fable_reserved` where the account
    /// stands at the Fable line, else `ending` inside the account's wind-down and past its end. The word stands
    /// whatever `AccountProjection::obstacle` holds. A paid source, a member with no priced tier and a member with no
    /// reading of a shared window read the verdict of the fit read itself: `fits` or `least_bad` for an api_key
    /// member, and `fits` for a usage-based seat and for a member with no priced tier.
    pub fit: &'static str,
    /// The runway the ladder ranks the member's rung by under the regime, over the shared windows: to the ceiling under
    /// `fits` and `rewrite_only`, to 1.0 under `least_bad`, where a paid source with a full bucket reads 0. None for an
    /// unbounded runway and for `ending`, `fable_reserved`, `at_ceiling` and `spent`.
    pub runway_ms: Option<i64>,
    /// The word of each plan window under the regime, by the window's id. A model week reads `at_ceiling` where it
    /// stands at the ceiling line for a request of its model, and `seven_day` reads `at_ceiling` or `fable_reserved`
    /// where a line closes the account to a request of a model with no week of its own.
    pub windows: BTreeMap<String, &'static str>,
}

/// The slow-down entry an account's last pinned selection wrote, with the pool's hold cap: the figures the holds apply.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AccountSlowDown {
    pub factor: f64,
    /// The realized speed the demand divides the pins' burn by.
    pub speed: f64,
    /// The span the factor reads under 1 for, `None` outside a span.
    pub span: Option<SlowDownSpan>,
    pub stretch_ms: i64,
    pub threshold_ms: i64,
    /// The share the stretch test compared with the ceiling at the read, `None` where the read's horizon less the
    /// threshold lay at or before the read.
    pub stretch_projection: Option<f64>,
    pub hold_ms: i64,
}

/// An account's open slow-down span as its projection reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlowDownSpan {
    /// When the factor first read under 1 since the span last closed, the instant the ramp grows from, kept through a
    /// return to 1 shorter than `SLOW_DOWN_WAIT_MS`.
    pub since: i64,
    /// The share of the factor the holds apply at the ask's instant, by the selection's own rule.
    pub ramp: f64,
}

/// One plan window of an account's projection: a window the account holds no reading of has none.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowProjection {
    pub predicted: f64,
    /// At the horizon.
    pub projection: f64,
    pub horizon: i64,
    /// The earlier of the reading's reset and the account's end, `None` with neither. `horizon` lies no further than
    /// five hours out, so the two differ where the wall lies further.
    pub wall: Option<i64>,
    /// Share per hour, the account's `burn_shares` on the window.
    pub burn: f64,
    /// The pins' burn over the speed with the live bookings' burn undivided, in share per hour.
    pub demand: f64,
    /// The pool's ceiling on the window, the line `runway_ms` reads to, so a reader of the runway takes the same line.
    pub ceiling: f64,
    /// The milliseconds the achieved burn takes to bring the window to its ceiling, read by `runway` as a pin's runway
    /// is: `Some(0)` at or past the ceiling, `None` with no burn or where the runway reaches the earlier of the
    /// reading's reset and the account's end that lies after the ask's instant.
    pub runway_ms: Option<i64>,
}

/// A pin with its burn decayed to now and its runway on its account: 0 where the router would move the pin or refuse
/// its next request at a line that closes its account, and otherwise the time until the account's projection reaches
/// the ceiling on the window that binds among those the pin's model draws. A window whose runway reaches the earliest
/// of its reset and the account's end that lies ahead binds nothing, since the quota resets or the account ends first.
#[derive(Clone, Debug, PartialEq)]
pub struct PinStanding {
    /// The pin with its four burn copies decayed with its pool's burn average and `burn_at` the instant they are
    /// decayed to. A pin never folded keeps its burn and its `burn_at` as stored.
    pub pin: PinRow,
    /// The unit the pin's burn is priced in on its account at the standing's instant, read by the selector's own
    /// predicate, so a reader of the pin never disagrees with a selection about it.
    pub burn_unit: BurnUnit,
    pub runway_ms: Option<i64>,
    /// `None` where the pin's account has no projection on any window the model draws (`runway_ms` null too),
    /// `Some(false)` for an unbounded runway, one no burn bounds or one that reaches the earliest of its window's reset
    /// and the account's end that lies ahead on every window (`runway_ms` null), `Some(true)` for a bounded one
    /// (`runway_ms` set).
    pub runway_bounded: Option<bool>,
    /// The window the runway reads, `None` unless it is bounded.
    pub binding: Option<String>,
    /// The account's figures from the slow-down entry in force, `None` without one.
    pub slow_down: Option<PinSlowDown>,
    /// The pin's cycle from its pace, `None` until two requests of the pin after its placement have measured a gap
    /// under the pool's burn average.
    pub cycle_ms: Option<f64>,
    /// The round's read of the pin's move at the destination a round's order would plan for it now, with no cost for a
    /// pin that no round can move.
    pub move_read: MoveRead,
}

impl PinStanding {
    /// Whether the pin's lane is the fast lane, by the test a shedding round reads to leave a fast-lane pin out of a
    /// window-share round.
    pub fn fast(&self) -> bool {
        lane_is_fast(&self.pin.lane)
    }
}

/// A standing pin's account as the slow-down entry in force reads it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PinSlowDown {
    pub factor: f64,
    /// The speed the account's holds realized.
    pub speed: f64,
    /// Whether the entry holds an open slow-down span, the test the account's `span` reads.
    pub slowed: bool,
}

/// What the companion's session route reads of one session.
#[derive(Clone, Debug, PartialEq)]
pub struct SessionStanding {
    pub display: Option<DisplayPin>,
    /// The session's agents that hold a pin.
    pub agents: usize,
    /// Those of them that hold a pin on another account than the display pin's.
    pub agents_elsewhere: usize,
}

/// The one pin of a session that the session line follows: the main agent's newest conversation pin, or the record of
/// it where that pin lapsed.
#[derive(Clone, Debug, PartialEq)]
pub struct DisplayPin {
    pub row: DisplayRow,
    /// The slow-down entry in force on the pin's account, `None` without one and for a record.
    pub slow_down: Option<PinSlowDown>,
    /// The end of the reset hold that stands on the pin, `None` with none and for a record.
    pub hold_until: Option<i64>,
    /// `None` for a record whose account left the eligible set. A live pin holds a value.
    pub own: Option<OwnRunway>,
    /// One entry per other eligible account, in the order of the account ids.
    pub moves: Vec<MoveRunway>,
    /// The newest turn that ended on the pin since the router started, `None` with none and for a record.
    pub last_request: Option<LastRequest>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LastRequest {
    pub at: i64,
    /// The share of the turn's prompt that the cache served, from 0 to 1.
    pub cache_read_share: f64,
}

// Boxing the pin would add an allocation to shrink a value that is built once per ask and moved once into the
// answering channel.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum DisplayRow {
    Live(PinRow),
    Lapsed(LapsedAgentRow),
}

/// The display pin's runway on its own account.
#[derive(Clone, Debug, PartialEq)]
pub struct OwnRunway {
    /// `None` for an unbounded runway.
    pub runway_ms: Option<i64>,
    /// The window that binds the pin, `None` where none does.
    pub window: Option<BindingWindow>,
}

/// The window that binds a runway, with the share its reading predicts at the read, the pool's ceiling on it and the
/// reading's reset, `None` where the reading names none.
#[derive(Clone, Debug, PartialEq)]
pub struct BindingWindow {
    pub window: String,
    pub utilization: f64,
    pub ceiling: f64,
    pub reset_at: Option<i64>,
}

impl BindingWindow {
    fn of(pool: &PoolRow, window: &str, projection: &Projection) -> BindingWindow {
        BindingWindow {
            window: window.to_string(),
            utilization: projection.predicted,
            ceiling: ceiling(pool, window),
            reset_at: projection.reset,
        }
    }
}

/// The display pin's runway after a move to one other eligible account.
#[derive(Clone, Debug, PartialEq)]
pub struct MoveRunway {
    pub account_id: String,
    /// `None` for an unbounded runway, 0 for none.
    pub runway_ms: Option<i64>,
}

/// What `RouterHandle::probe_holds` names at the task's clock.
#[derive(Clone, Debug, Default)]
pub struct ProbeHolds {
    /// `(pool, account)` of each member whose spend rows refuse it at the task's clock.
    pub budgets: BTreeSet<(String, String)>,
    /// The accounts whose usage credits block the fast lane.
    pub credits: BTreeSet<String>,
    /// Each window at which a line of a pool closes a member to a standard request at the task's clock, under each
    /// pool the account is a member of.
    pub line_windows: Vec<LineWindow>,
    /// The accounts whose overage evidence stands at the task's clock, under each overage policy of their pools.
    pub overage: BTreeSet<String>,
    /// The usage-based seats at their spend cap.
    pub spent: BTreeSet<String>,
    /// The `PinKey` of each standard pin that the spent rule would move at the task's clock, in a pool whose spent rule
    /// is on. Off a plan window that reads spent, in a pool under `allow`, it leaves out a pin whose session holds
    /// account state and each pin on an account that `credits` lists. Off an account that a line of the pin's pool
    /// closes to the pin's model, under each overage policy and whatever `credits` lists, it leaves out a pin of the
    /// hold class alone.
    pub spent_moves: HashSet<PinKey>,
    /// Each `(account, window)` that reads spent at the task's clock, as the spent rule reads it, with the window's
    /// reset, `None` where the reading names none.
    pub spent_windows: Vec<(String, String, Option<i64>)>,
}

/// An account that a line of a pool closes, as the selector reads it at the task's clock.
#[derive(Clone, Debug, PartialEq)]
pub struct LineWindow {
    pub pool_id: String,
    pub account_id: String,
    /// The line's window: a weekly window at the ceiling line, `seven_day` at the Fable line.
    pub window: String,
    /// The window's reset, `None` where the reading names none.
    pub reset: Option<i64>,
    pub line: Line,
    /// Whether the line refuses a turn where no account is open: the ceiling line, and the Fable line under `refuse`.
    pub refuses: bool,
}

/// A plan window of the account started again out of turn: a later reset ahead of the stored one's turn with a fallen
/// figure, a poll's reading of the 5-hour window that names no reset ahead of that turn with a fallen figure, or a
/// weekly window's fall under its standing reset. The task sends it once per sample report that is the first to show a
/// window's restart, and once per poll report under a weekly window's fall that no profile read has answered inside
/// `DROP_WAIT_MS`.
#[derive(Clone, Debug)]
pub struct WindowRestart {
    pub account_id: String,
    pub incarnation: u64,
}

/// One change of state of a conversation pin of the main agent, announced where the routing task makes it.
#[derive(Clone, Debug, PartialEq)]
pub struct PinAction {
    pub key_id: String,
    pub session_id: String,
    /// The instant of the selection or of the edge that made the change, in epoch milliseconds.
    pub at: i64,
    pub kind: PinActionKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum PinActionKind {
    BindEnded {
        class: BindClass,
        cause: Option<BindCauseKind>,
    },
    Bound {
        bind: PinBind,
        own_ms: Option<i64>,
        best_move_ms: Option<i64>,
    },
    BoundAccountFull {
        window: String,
        state: FullState,
        reset_at: Option<i64>,
    },
    HoldEnded {
        /// `Reset` or `SlowDown`.
        reason: HoldReason,
        window: String,
        requests: u64,
        waited_ms: i64,
        from: i64,
        to: i64,
    },
    HoldStarted {
        /// `Reset` or `SlowDown`.
        reason: HoldReason,
        window: String,
        /// The instant that a reset hold waits for, `None` for a slow-down period.
        until: Option<i64>,
    },
    PinMoved {
        rule: &'static str,
        account_id: String,
        rewrite_tokens: u64,
        dropped_thinking_tokens: Option<u64>,
    },
}

/// Why a bound account's runway reads 0: the pool's ceiling, or a window whose share stands at 1 or above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullState {
    Ceiling,
    Spent,
}

#[derive(Clone)]
pub struct RouterHandle {
    actions: broadcast::Sender<PinAction>,
    affinity: Arc<RwLock<AffinityMap>>,
    /// The reports the closed queue refused, one counter per kind at its position in `Report::KINDS`; the
    /// process's alone, zero at start.
    dropped: Arc<[AtomicU64; Report::KINDS.len()]>,
    /// The refusal records a full or closed mailbox refused, counted for this process alone from zero at start.
    dropped_refusals: Arc<AtomicU64>,
    events: broadcast::Sender<RouterEvent>,
    in_flight: InFlight,
    load_counts: LoadCounts,
    /// The replacing readings the loop has not drained yet, shared with the task.
    pending: Pending,
    reports: Arc<ReportSequence>,
    restarts: broadcast::Sender<WindowRestart>,
    snapshot: Arc<RwLock<Arc<RegistrySnapshot>>>,
    tx: mpsc::Sender<Command>,
    /// The state writer's figures, kept by the loop and the writer.
    writer: Arc<WriterShared>,
}

impl RouterHandle {
    pub fn snapshot(&self) -> Arc<RegistrySnapshot> {
        current(&self.snapshot)
    }

    /// The shared in-flight table: an account ticket per wire attempt, a leg's first handed out with its selection.
    pub fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }

    pub fn load_counts(&self) -> LoadCounts {
        self.load_counts
    }

    /// Lets the first purge run, under `RouterConfig::hold_first_purge`. A stopped task takes nothing.
    pub async fn release_purge(&self) {
        let _ = self.tx.send(Command::ReleasePurge).await;
    }

    /// What changed in the routing state, as it changes. A receiver that falls behind loses the oldest
    /// events and is told so; the task never waits on a receiver.
    pub fn subscribe_events(&self) -> broadcast::Receiver<RouterEvent> {
        self.events.subscribe()
    }

    /// The restarts as the task reads them. A receiver that falls behind loses the oldest and is told so, and the task
    /// never waits on a receiver.
    pub fn subscribe_restarts(&self) -> broadcast::Receiver<WindowRestart> {
        self.restarts.subscribe()
    }

    /// The actions as the task announces them. A receiver that falls behind loses the oldest and is told so, and the
    /// task never waits on a receiver.
    pub fn subscribe_actions(&self) -> broadcast::Receiver<PinAction> {
        self.actions.subscribe()
    }

    pub async fn select(&self, request: SelectRequest) -> Result<SelectAnswer, RouterGone> {
        self.ask(|reply| Command::Select {
            request: Box::new(request),
            reply,
        })
        .await
    }

    /// A request the relay refused before asking for a selection, recorded as the request's one decision: sends
    /// `Command::RecordRefusal { request, refusal }` through `try_send` and never waits for mailbox room, so the
    /// 403 toward the client is not delayed by a full router queue. A full or closed mailbox drops the record,
    /// counted in `dropped_refusals` beside a warn. The loop's arm builds `DecisionRecord::refused` on its snapshot
    /// and emits the `Decision`.
    pub fn record_refusal(&self, request: RefusedRequest, refusal: RefusalFacts) {
        let request_id = request.request_id.clone();
        if self
            .tx
            .try_send(Command::RecordRefusal { request, refusal })
            .is_err()
        {
            self.dropped_refusals.fetch_add(1, Ordering::Relaxed);
            tracing::warn!(
                request = %request_id,
                "the router's mailbox could not take a refusal's record, which is dropped"
            );
        }
    }

    /// The refusal records a full or closed mailbox refused, beside `dropped_reports`. It counts this process's
    /// alone, from zero at start.
    pub fn dropped_refusals(&self) -> u64 {
        self.dropped_refusals.load(Ordering::Relaxed)
    }

    /// Waits for a mailbox slot: a report is a fact about the past that must land. The relay's end-of-answer
    /// reports await after the client's answer, so a slow loop holds the request's ticket and never the client;
    /// its pre-dial ones (a failover report between legs, `touch_key`) await before selection, where no client
    /// byte has gone out yet. Its report of an organization awaits between the upstream's head and the client's, only
    /// where the head names another organization than the snapshot holds, so a full mailbox holds that one answer's
    /// head. A replacing reading (a sample, an overage or credits state, an account state, the member spends, the
    /// ledger's accounting) is written into the pending map under its key and a wake-up marker try-sent: the newest
    /// reading always lands and the producer never waits. `Some(seq)` for an `Affinity` report's number, the sequence
    /// taken once the slot is held so numbers enter the queue in order; `None` otherwise, and for a report the closed
    /// channel refused at shutdown, the one drop left and the one the counters still count.
    pub async fn report(&self, report: Report) -> Option<u64> {
        let report = self.pend(report)?;
        match self.tx.reserve().await {
            Ok(permit) => self.through(permit, report),
            Err(_) => {
                self.count_drop(report.kind());
                None
            }
        }
    }

    /// `report` without the wait: a control fact takes a mailbox slot only if one is free now, else comes back
    /// as `Err` for the caller to await with `report` once nothing waits on it. A replacing reading never waits,
    /// so it is always `Ok`.
    pub fn try_report(&self, report: Report) -> Result<Option<u64>, Box<Report>> {
        let Some(report) = self.pend(report) else {
            return Ok(None);
        };
        match self.tx.try_reserve() {
            Ok(permit) => Ok(self.through(permit, report)),
            Err(mpsc::error::TrySendError::Full(())) => Err(Box::new(report)),
            Err(mpsc::error::TrySendError::Closed(())) => {
                self.count_drop(report.kind());
                Ok(None)
            }
        }
    }

    /// Folds a replacing reading into the pending map and answers `None`; hands a control fact back.
    fn pend(&self, report: Report) -> Option<Report> {
        let kind = report.kind();
        // The kind's counter is found only on a drop, so a kind missing from the list would otherwise pass every
        // test that never stops the task.
        debug_assert!(
            Report::KINDS.contains(&kind),
            "the report kind `{kind}` is missing from Report::KINDS"
        );
        let Some(key) = report.coalesce_key() else {
            return Some(report);
        };
        let dropped = {
            let mut pending = self.pending.lock().expect(PENDING_POISONED);
            match pending.mailbox {
                Mailbox::Closed => true,
                mailbox => {
                    let inserted = match pending.readings.entry(key) {
                        btree_map::Entry::Occupied(mut held) => {
                            report.merge_into(held.get_mut());
                            false
                        }
                        btree_map::Entry::Vacant(slot) => {
                            slot.insert(report);
                            true
                        }
                    };
                    // One marker per key: a reading that replaced a pending one is covered by that one's marker, or
                    // by the busy loop's next drain when the full mailbox refused it. Sent under the lock, so the
                    // shutdown's close cannot fall between the state read and the send. While `Closing`, the final
                    // drain takes the reading; an open mailbox that is closed anyway lost its loop without that
                    // drain.
                    mailbox == Mailbox::Open
                        && if inserted {
                            matches!(
                                self.tx.try_send(Command::Coalesced),
                                Err(mpsc::error::TrySendError::Closed(_))
                            )
                        } else {
                            self.tx.is_closed()
                        }
                }
            }
        };
        if dropped {
            self.count_drop(kind);
        }
        None
    }

    /// Sends a control fact through a held slot. An affinity report takes its number under the sequence lock
    /// with the send, so a later number never enters the queue ahead of an earlier one and the watermark the task
    /// publishes in queue order covers every number below it.
    fn through(&self, permit: mpsc::Permit<'_, Command>, report: Report) -> Option<u64> {
        if !matches!(report, Report::Affinity(_)) {
            permit.send(Command::Report(report, None));
            return None;
        }
        let mut next = self
            .reports
            .next
            .lock()
            .expect("report sequence lock poisoned");
        let seq = *next + 1;
        permit.send(Command::Report(report, Some(seq)));
        *next = seq;
        Some(seq)
    }

    fn count_drop(&self, kind: &'static str) {
        let index = Report::KINDS
            .iter()
            .position(|k| *k == kind)
            .expect("every kind is listed");
        self.dropped[index].fetch_add(1, Ordering::Relaxed);
        tracing::warn!(kind, "the router task has stopped, a report was dropped");
    }

    /// The reports the closed queue refused at shutdown, per kind in `Report::KINDS` order; never persisted.
    pub fn dropped_reports(&self) -> Vec<(&'static str, u64)> {
        Report::KINDS
            .iter()
            .zip(self.dropped.iter())
            .map(|(kind, count)| (*kind, count.load(Ordering::Relaxed)))
            .collect()
    }

    /// The sequence of the last affinity report the task applied.
    pub fn applied_report(&self) -> u64 {
        self.reports.applied.load(Ordering::Acquire)
    }

    /// Resolves true once the task has applied the report numbered `seq`, false at `deadline`.
    pub async fn wait_for_report(&self, seq: u64, deadline: Instant) -> bool {
        wait_until(&self.reports.applied_notify, Some(deadline), || {
            self.applied_report() >= seq
        })
        .await
    }

    /// A spelling the catalog cache resolved to the dated id the API lists. Waits for room in the queue
    /// rather than dropping, and answers once the state keys the spelling's pins and cooldowns on the dated
    /// id: a caller that names requests by the dated id only after this answers never runs ahead of the rows.
    pub async fn resolve(&self, spelling: &str, dated_id: &str, at: i64) -> Result<(), RouterGone> {
        let (spelling, dated_id) = (spelling.to_string(), dated_id.to_string());
        self.ask(|reply| Command::Resolve {
            spelling,
            dated_id,
            at,
            reply,
        })
        .await
    }

    /// The name the state keys each model's rows on, in the order asked: one ask for every model a caller
    /// retained, so a sweep never queues one command per model in front of selection.
    pub async fn canonicals(&self, models: Vec<String>) -> Result<Vec<String>, RouterGone> {
        self.ask(|reply| Command::Canonicals { models, reply })
            .await
    }

    /// Loads the registry again and answers once the new snapshot is in force. The load runs beside the loop and
    /// is shared: a reload asked while one runs waits for one more, since the write it follows may postdate the
    /// running load's read. A failed load leaves the previous snapshot in force and answers `Load`; a reload still
    /// waiting when the router shuts down answers `Gone`, since the shutdown drops its load's answer with every
    /// other command queued behind it.
    pub async fn reload(&self) -> Result<(), ReloadError> {
        self.ask(|reply| Command::Reload { reply })
            .await?
            .map_err(ReloadError::Load)
    }

    /// Tells the routing task that a read of the account's profile, which left at `left_at`, answered and its pair is
    /// stored, with the router reloaded where the pair changed. A pending fall of one of the account's windows whose
    /// first reading came at or before `left_at` is written at the next poll behind it, and one whose first reading
    /// came behind `left_at` keeps waiting. An answer for a holder that the snapshot no longer names sets nothing.
    pub async fn profile_answered(
        &self,
        account_id: &str,
        incarnation: u64,
        left_at: i64,
    ) -> Result<(), RouterGone> {
        let account_id = account_id.to_string();
        self.ask(|reply| Command::ProfileAnswered {
            account_id,
            incarnation,
            left_at,
            reply,
        })
        .await
    }
    /// The first call drains the queue and the writer, then answers `Ok(())`. A later one answers
    /// `Err(RouterGone)`, because the task it would ask has already stopped.
    pub async fn shutdown(&self) -> Result<(), RouterGone> {
        self.ask(|reply| Command::Shutdown { reply }).await
    }
    /// Whether the router loop still receives commands; false once the task ended, which is the condition every
    /// `ask` reports as `RouterGone`.
    pub fn is_alive(&self) -> bool {
        !self.tx.is_closed()
    }
    pub async fn clear_cooldown(
        &self,
        account_id: &str,
        scope: CooldownScope,
    ) -> Result<bool, RouterGone> {
        let a = account_id.to_string();
        self.ask(|reply| Command::ClearCooldown {
            account_id: a,
            scope,
            reply,
        })
        .await
    }
    pub async fn pins(&self) -> Result<Vec<PinRow>, RouterGone> {
        self.ask(|reply| Command::Pins { reply }).await
    }
    /// The key and the holder of each pin that stands under `keys`, the key as the state holds it under the resolved
    /// model. A key with no pin answers no row.
    pub async fn pins_of(&self, keys: Vec<PinKey>) -> Result<HashMap<PinKey, Holder>, RouterGone> {
        self.ask(|reply| Command::PinsOf { keys, reply }).await
    }
    /// The pins with their standing, the one ask the sessions list makes.
    pub async fn pins_standing(&self) -> Result<Vec<PinStanding>, RouterGone> {
        self.ask(|reply| Command::PinsStanding { reply }).await
    }
    /// The standing of one session's pins under a key and its generation, in no order: the companion's read, which
    /// leaves every other pin's standing uncomputed on the loop that serves selection.
    pub async fn session_pins_standing(
        &self,
        key_id: &str,
        key_generation: i64,
        session_id: &str,
    ) -> Result<Vec<PinStanding>, RouterGone> {
        let (key_id, session_id) = (key_id.to_string(), session_id.to_string());
        self.ask(|reply| Command::SessionPinsStanding {
            key_id,
            key_generation,
            session_id,
            reply,
        })
        .await
    }
    /// What the companion's session route shows of one session under a key and its generation: its display pin with
    /// the pin's runway on its own account and after a move to each other eligible account, and its agents. One read of
    /// the state that selects nothing and writes nothing.
    pub async fn session_standing(
        &self,
        key_id: &str,
        key_generation: i64,
        session_id: &str,
    ) -> Result<SessionStanding, RouterGone> {
        let (key_id, session_id) = (key_id.to_string(), session_id.to_string());
        self.ask(|reply| Command::SessionStanding {
            key_id,
            key_generation,
            session_id,
            reply,
        })
        .await
    }
    /// The standing of the pins under `pool_id`'s keys, in the pins' key order: the pool pins read, which leaves every
    /// other pool's pins uncomputed on the loop that serves selection. A pool the registry does not hold answers none.
    pub async fn pool_pins_standing(&self, pool_id: &str) -> Result<Vec<PinStanding>, RouterGone> {
        let pool_id = pool_id.to_string();
        self.ask(|reply| Command::PoolPinsStanding { pool_id, reply })
            .await
    }
    /// Every member of `pool_id` with its projections, its Pace score, its slow-down entry in force, its obstacle and
    /// its budgets under that pool's settings (the pins the pool keeps, its burn average, its ceiling), one ask, one
    /// instant, by account: an api_key account answers its score alone, and a pool the registry does not hold answers
    /// none.
    pub async fn projections(&self, pool_id: &str) -> Result<Vec<AccountProjection>, RouterGone> {
        let pool_id = pool_id.to_string();
        self.ask(|reply| Command::Projections { pool_id, reply })
            .await
    }
    /// The live pins counted per pool by the loop itself, sorted by pool: the metrics scrape reads the counts
    /// rather than a copy of the pin table.
    pub async fn pins_by_pool(&self) -> Result<Vec<(String, u64)>, RouterGone> {
        self.ask(|reply| Command::PinsByPool { reply }).await
    }
    /// What the selector's tests read against a probe at the task's clock: the pool members whose spend rows refuse
    /// them, the accounts whose usage credits block the fast lane, the accounts whose overage evidence stands under
    /// each overage policy of their pools, the usage-based seats at their spend cap, the standard pins that the spent
    /// rule would move, the plan windows that read spent and the windows at which a line closes an account. The
    /// selector itself passes a probe on a spent plan window and at a line, which the keepalive gate holds. One ask for
    /// the seven, so a keepalive tick queues no command per recipe.
    pub async fn probe_holds(&self) -> Result<ProbeHolds, RouterGone> {
        self.ask(|reply| Command::ProbeHolds { reply }).await
    }
    pub async fn cooldowns(&self) -> Result<Vec<CooldownRow>, RouterGone> {
        self.ask(|reply| Command::Cooldowns { reply }).await
    }
    /// Each `funding_required` account's retry instant as `(account_id, retry_at)`, sorted by account. A marked
    /// account has none after a restart until its first retry claims it.
    pub async fn funding_retries(&self) -> Result<Vec<(String, i64)>, RouterGone> {
        self.ask(|reply| Command::FundingRetries { reply }).await
    }
    /// Every budgeted member's spend as the ledger last reported it, from the state's table alone: the
    /// analytics route reads this rather than querying the ledger a second time.
    pub async fn member_spends(&self) -> Result<Vec<MemberSpend>, RouterGone> {
        self.ask(|reply| Command::MemberSpends { reply }).await
    }
    /// One ask for the whole map: a scrape must not queue one command per account in front of selection.
    pub async fn overages(&self) -> Result<Vec<(String, OverageEvidence)>, RouterGone> {
        self.ask(|reply| Command::Overages { reply }).await
    }
    /// One ask for every account's latest utilization sample, each plan window predicted at the task's clock, so
    /// a rule sweep never queues one command per account in front of selection.
    pub async fn samples(&self) -> Result<Vec<(String, UtilizationSample)>, RouterGone> {
        self.ask(|reply| Command::Samples { reply }).await
    }
    /// One ask for every account's stored sample, each window as the router stores it, after the hold at the wall and
    /// its refinement of a head, with no charge since added and no passed reset rolled, for a view that shows the
    /// reading itself.
    pub async fn reported_samples(&self) -> Result<Vec<(String, UtilizationSample)>, RouterGone> {
        self.ask(|reply| Command::ReportedSamples { reply }).await
    }
    /// Every usage-based account's spend window at the router's clock.
    pub async fn spend_windows(&self) -> Result<Vec<(String, SpendWindow)>, RouterGone> {
        self.ask(|reply| Command::SpendWindows { reply }).await
    }
    /// `rotated_at` is the key's rotation the caller authenticated under, so a touch that lands after a later
    /// rotation stamps nothing on the new grace. Waits for a slot as a report does; a stopped task takes none.
    pub async fn touch_key(&self, key_id: &str, presented: Presented, rotated_at: Option<i64>) {
        let _ = self
            .tx
            .send(Command::Touch {
                key_id: key_id.to_string(),
                presented,
                rotated_at,
            })
            .await;
    }

    /// Commands waiting in the mailbox now: the figure that reads a wedged loop.
    pub fn queued(&self) -> usize {
        COMMANDS - self.tx.capacity()
    }

    pub fn writer_status(&self) -> WriterStatus {
        WriterStatus {
            depth: self.writer.depth.load(Ordering::Relaxed),
            deferred: self.writer.deferred.load(Ordering::Relaxed),
            degraded: self.writer.degraded.load(Ordering::Relaxed),
            failed_batches: self.writer.failed_batches.load(Ordering::Relaxed),
        }
    }

    async fn ask<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> Command,
    ) -> Result<T, RouterGone> {
        let (reply, rx) = oneshot::channel();
        self.tx.send(make(reply)).await.map_err(|_| RouterGone)?;
        rx.await.map_err(|_| RouterGone)
    }
}

/// Compiled only under the `debug-hooks` feature, which a dependent's dev-dependency turns on, so a release build
/// carries no way to park the task's loop, to put an event of its own on the task's broadcast or to stamp the 5-hour
/// window of the projection test.
#[cfg(any(test, feature = "debug-hooks"))]
impl RouterHandle {
    /// Stamps the 5-hour window of the projection test on the account as over the ceiling since `at` under the
    /// reading's `reset`, in the place of a stamp the window held, answering once the task has the stamp, so a
    /// selection sent after it reads it.
    pub async fn stamp_projection_over(
        &self,
        pool_id: &str,
        account_id: &str,
        at: i64,
        reset: Option<i64>,
    ) {
        self.ask(|reply| Command::StampProjectionOver {
            pool_id: pool_id.to_string(),
            account_id: account_id.to_string(),
            at,
            reset,
            reply,
        })
        .await
        .expect("the router task is running");
    }

    /// Parks the loop before its next command until the guard drops, so a test can fill the queue.
    pub async fn park_loop(&self) -> LoopPark {
        let (release, parked) = oneshot::channel();
        // Answered once the loop has taken the park off the queue, so the parked command holds no slot.
        self.ask(|reply| Command::Park {
            release: parked,
            reply,
        })
        .await
        .expect("the router task is running");
        LoopPark {
            release: Some(release),
        }
    }

    /// Puts `event` on the broadcast as the loop puts its own, so a test can order what a subscriber receives
    /// against a store write the loop never made.
    pub fn emit(&self, event: RouterEvent) {
        let _ = self.events.send(event);
    }
}

/// The router loop parked from `RouterHandle::park_loop` until this drops.
#[cfg(any(test, feature = "debug-hooks"))]
pub struct LoopPark {
    release: Option<oneshot::Sender<()>>,
}

#[cfg(any(test, feature = "debug-hooks"))]
impl Drop for LoopPark {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

impl ConversationLookup for RouterHandle {
    /// The snapshot's own incarnation reading, so a stale conversation never outlives the account it named.
    fn conversation(&self, query: &ConversationQuery<'_>) -> Option<ConversationMatch> {
        let snapshot = self.snapshot();
        self.affinity
            .read()
            .expect("affinity lock poisoned")
            .conversation(query, |account_id| snapshot.incarnation(account_id))
    }

    fn predecessor(&self, query: &PredecessorQuery<'_>) -> Option<String> {
        let snapshot = self.snapshot();
        self.affinity
            .read()
            .expect("affinity lock poisoned")
            .predecessor(query, |account_id| snapshot.incarnation(account_id))
    }
}

struct Task {
    actions: broadcast::Sender<PinAction>,
    cancel: HashMap<String, CancellationToken>,
    clock: Clock,
    config: RouterConfig,
    /// The writes the full channel could not take; while it holds any, every new write folds into it.
    deferred: Deferred,
    events: broadcast::Sender<RouterEvent>,
    /// The loop's own way back into its mailbox, weak so it never keeps its receiver alive: upgraded for the one
    /// load a task runs, and dropped with that task.
    handle_tx: mpsc::WeakSender<Command>,
    /// The pin a failover invalidated or the purge took off a deleted account, under its key. The next select for that
    /// same key while the entry stands lands on the row's figures and reports a migration rather than a fresh pin, and
    /// the purge or that select, whichever meets it first, drops an entry that lapsed. Memory only, so a restart drops
    /// every entry.
    invalidated: HashMap<PinKey, Invalidated>,
    /// The reloads the running load answers, those that were waiting when it started, and `None` while no registry
    /// load runs. At most one does.
    load_waiters: Option<Vec<oneshot::Sender<Result<(), String>>>>,
    /// While set the loop skips the purge tick, so no purge runs. `Command::ReleasePurge` clears it, and the first
    /// purge runs at the first tick after it.
    purge_held: bool,
    /// Whether a purge ran since the start: the first one announces the restored state again.
    purged: bool,
    pending: Pending,
    /// The weekly falls a head or a poll showed, per account and window, each waiting for the answer of the account's
    /// profile read or for `DROP_WAIT_MS`, which a later poll under the same reset reads in place of the stored
    /// reading. Kept in memory beside `spent_announced`, so a restart before the writing poll loses the drop, and a
    /// holder that `swap` forgets takes its own along.
    pending_drops: HashMap<(String, String), PendingDrop>,
    /// The reloads that arrived while a load ran, which one more load answers: the write each follows may postdate
    /// the running load's read.
    reload_waiters: Vec<oneshot::Sender<Result<(), String>>>,
    reports: Arc<ReportSequence>,
    /// The reset last announced per account and window, by a sample or by the clock, so one passing reset is
    /// announced once whichever saw it first.
    reset_announced: HashMap<(String, String), i64>,
    /// A channel of its own rather than an event, since a restart writes no event row and no frame of the events
    /// stream.
    restarts: broadcast::Sender<WindowRestart>,
    snapshot: Arc<RwLock<Arc<RegistrySnapshot>>>,
    /// The reset each account and window's wall was announced for, `None` where the reading named no reset, as a
    /// 5-hour window open past its reset does, beside the instant of the announcement, or of the reset's passing for a
    /// wall that went on past it: a charge, a booking or a sample announces a wall once per reset cycle, and the sample
    /// that confirms it names that cycle's reset and announces nothing.
    spent_announced: HashMap<(String, String), (Option<i64>, i64)>,
    state: RoutingState,
    store: Arc<Store>,
    /// The rotation each slot's last touch was stamped under, beside its timestamp: a touch under a different
    /// rotation is a first sight of that presentation, not a repeat the grace period should swallow.
    touched_at: HashMap<(String, Presented), (i64, Option<i64>)>,
    /// The pool members inside their wind-down at the last purge, by pool and account: a member's start is the
    /// tick that first finds it there.
    winding: HashSet<(String, String)>,
    writer: mpsc::Sender<Vec<StateWrite>>,
    /// Resolves once the writer has landed everything it was sent and exited; `shutdown` waits on it.
    writer_done: Option<oneshot::Receiver<()>>,
    writer_status: Arc<WriterShared>,
}

pub fn spawn(
    store: Arc<Store>,
    clock: Clock,
    config: RouterConfig,
) -> Result<RouterHandle, StoreError> {
    let now = clock();
    store.purge_cooldowns_before(now)?;
    store.purge_stale_windows()?;
    let registry = store.load_registry()?;
    // Built here as well as on each reload, else no guardrail would run between the start and the first reload.
    let guardrails = crate::CompiledGuardrails::build(&registry);
    let initial = Arc::new(
        RegistrySnapshot::from_load(registry, store.digest_key(), now, 1)
            .with_guardrails(guardrails),
    );
    let load = store.load_routing()?;
    let load_counts = LoadCounts::of(&load, &initial, now);
    let mut state = RoutingState::from_load(load);
    state.drop_usage_based_overage(&initial);
    state.mark_restored_lapses(now);
    state.drop_thinking_sums_of_gone_holders(&initial);
    let snapshot = Arc::new(RwLock::new(initial));
    // A restored wall keeps the anchor its stored pair gives it: without the seed every within-margin head after a
    // restart would move the clamp's anchor onto its own instant and hold the account spent past the window's length.
    let spent_announced: HashMap<(String, String), (Option<i64>, i64)> = state
        .samples()
        .into_iter()
        .flat_map(|(account_id, sample)| {
            sample
                .windows
                .into_iter()
                .filter_map(move |(window, reading)| {
                    (is_plan_window(&window) && reading.utilization >= 1.0).then(|| {
                        (
                            (account_id.clone(), window),
                            (reading.reset, reading.observed_at),
                        )
                    })
                })
        })
        .collect();
    // One table, shared by the handle (the relay's synchronous tickets) and the state (the selector's cap
    // partition), so a count is exact wherever it is read.
    let in_flight = InFlight::default();
    state.set_in_flight(in_flight.clone());
    state.set_rates(config.rates.clone());
    state.set_share(config.share.clone());
    // Shared the same way, so the relay's conversation climb reads the map under the same lock the report
    // handler writes, without a command round trip.
    let affinity = state.affinity();
    let (tx, mut rx) = mpsc::channel(COMMANDS);
    // Bounded so a stalled store cannot grow the channel without limit; past the bound the loop keeps the writes in
    // `deferred`, coalesced by row, which the state's own caps bound.
    let (writer, mut writes) = mpsc::channel::<Vec<StateWrite>>(WRITER_DEPTH);
    let (done_tx, done_rx) = oneshot::channel();
    let (events, _) = broadcast::channel(EVENTS);
    let (restarts, _) = broadcast::channel(RESTARTS);
    let (actions, _) = broadcast::channel(ACTIONS);
    let reports = Arc::new(ReportSequence::default());
    let pending = Pending::default();
    let writer_status = Arc::new(WriterShared::default());
    let handle = RouterHandle {
        actions: actions.clone(),
        affinity,
        dropped: Arc::default(),
        dropped_refusals: Arc::default(),
        events: events.clone(),
        in_flight,
        load_counts,
        pending: pending.clone(),
        reports: reports.clone(),
        restarts: restarts.clone(),
        snapshot: snapshot.clone(),
        tx: tx.clone(),
        writer: writer_status.clone(),
    };
    let writer_store = store.clone();
    let writer_figures = writer_status.clone();
    // Weak: a strong sender would keep the loop running after the last handle is gone, and with it the process
    // lock a reopened on-disk store needs back.
    let writer_tx = tx.downgrade();
    tokio::spawn(async move {
        let mut writer = Writer {
            store: writer_store,
            figures: writer_figures,
            rekey: None,
            remainder: None,
        };
        // One batch at a time, in order: two blocking writes racing on separate threads could land a delete
        // before the upsert it was meant to follow.
        while let Some(first) = writes.recv().await {
            writer.figures.depth.fetch_sub(1, Ordering::Relaxed);
            // Everything queued since the last wake lands in one commit, so the registry pays one commit per
            // wake, and wakes coalesce under load.
            let mut batch = first;
            while let Ok(more) = writes.try_recv() {
                writer.figures.depth.fetch_sub(1, Ordering::Relaxed);
                batch.extend(more);
            }
            // An account-state mark that landed changes what the snapshot has to say, so the loop is asked for a
            // reload once the write is on disk rather than before. The rows whose state it moved go first, so their
            // events leave ahead of the snapshot that shows them.
            let marks = writer.wake(batch).await;
            if marks.landed || !marks.funding.is_empty() {
                if let Some(tx) = writer_tx.upgrade() {
                    // Ahead of the reload, so the swap it leads to finds each funding retry's write acknowledged.
                    if !marks.funding.is_empty() {
                        let _ = tx
                            .send(Command::FundingWritten {
                                rows: marks.funding,
                            })
                            .await;
                    }
                    if marks.landed {
                        if !marks.moved.is_empty() {
                            let _ = tx.send(Command::StateMoved { rows: marks.moved }).await;
                        }
                        let (reply, _rx) = oneshot::channel();
                        let _ = tx.send(Command::Reload { reply }).await;
                    }
                }
            }
        }
        writer.retry().await;
        let _ = done_tx.send(());
    });
    let purge_held = config.hold_first_purge;
    let mut task = Task {
        actions,
        cancel: HashMap::new(),
        clock,
        config,
        deferred: Deferred::default(),
        events,
        handle_tx: tx.downgrade(),
        invalidated: HashMap::new(),
        load_waiters: None,
        purge_held,
        purged: false,
        pending,
        pending_drops: HashMap::new(),
        reload_waiters: Vec::new(),
        reports,
        reset_announced: HashMap::new(),
        restarts,
        snapshot,
        spent_announced,
        state,
        store,
        touched_at: HashMap::new(),
        winding: HashSet::new(),
        writer,
        writer_done: Some(done_rx),
        writer_status,
    };
    drop(tx);
    tokio::spawn(async move {
        let mut purge = tokio::time::interval(task.config.purge_interval);
        purge.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            task.offer_deferred();
            task.drain_pending();
            tokio::select! {
                command = rx.recv() => match command {
                    Some(Command::Shutdown { reply }) => {
                        // Nothing queued behind the shutdown is served: the handles that sent it are done.
                        close_mailbox(&task.pending, &mut rx);
                        while let Some(command) = rx.recv().await {
                            if matches!(
                                command,
                                Command::Report(..)
                                    // A resolution is a report with an answer: it lands with the drain rather
                                    // than leaving the catalog cache to publish the spelling again after a restart.
                                    | Command::Resolve { .. }
                                    // The mailbox took it, so it is emitted rather than lost uncounted.
                                    | Command::RecordRefusal { .. }
                                    | Command::StateMoved { .. }
                            ) {
                                task.handle(command).await;
                            }
                        }
                        // A reading inserted after the last turn's drain lands as a queued report does.
                        task.final_drain();
                        // A clean shutdown loses none of the refreshes since the last purge tick.
                        let drained = task
                            .state
                            .affinity()
                            .write()
                            .expect("affinity lock poisoned")
                            .drain();
                        if !drained.is_empty() {
                            task.write(vec![StateWrite::UpsertAffinity(drained)]);
                        }
                        task.drain_writer().await;
                        let _ = reply.send(());
                        break;
                    }
                    Some(command) => task.handle(command).await,
                    None => {
                        task.final_drain();
                        task.drain_writer().await;
                        break;
                    }
                },
                _ = purge.tick(), if !task.purge_held => task.purge(),
                // A slot the writer frees takes the backlog at the top of the next turn, so a store that recovers
                // clears `degraded` without waiting on a command or the purge tick.
                _ = task.writer_room(), if !task.deferred.is_empty() => {}
            }
        }
    });
    Ok(handle)
}

/// What one wake landed, all of it routing state the store commits at `NORMAL`: a power loss may take the last of
/// it, which the next requests rebuild, and an operator's cooldown clear among it is made again.
/// `refused` is the first refusal's error and `skipped` how many writes the store refused on their own; `stopped` is
/// the database-wide failure that gave up the rest of the wake, `left` how many writes it left unapplied, counting the
/// one it met, and `remainder` those writes in order, rekeys among them; `rekey` is the refused rekey the writer tries
/// once more.
struct Landed {
    marks: Marks,
    refused: Option<StoreError>,
    skipped: usize,
    stopped: Option<StoreError>,
    left: usize,
    rekey: Option<Box<RekeyWrite>>,
    remainder: Vec<StateWrite>,
}

/// An account-state row a writer wake moved, for the loop's `AccountStateChanged`: the state written, the row's
/// identity after the write and the cause the write stored.
struct MovedState {
    account_id: String,
    state: AccountState,
    incarnation: u64,
    revision: u64,
    cause: StateCause,
    detail: Option<String>,
}

/// A funding mark's write as the writer finished it, for the retry entry `ordinal` names: the row's revision after
/// it, `None` when the fences refused it.
struct FundingWritten {
    account_id: String,
    incarnation: u64,
    ordinal: u64,
    revision: Option<u64>,
}

/// What a wake's account-state writes did: whether any passed its fences, which the snapshot is rebuilt from even
/// when the state was already the one written, the rows whose state moved, which alone are transitions, and the
/// funding marks it finished, landed or refused.
#[derive(Default)]
struct Marks {
    landed: bool,
    moved: Vec<MovedState>,
    funding: Vec<FundingWritten>,
}

impl Marks {
    fn absorb(&mut self, other: Marks) {
        self.landed |= other.landed;
        self.moved.extend(other.moved);
        self.funding.extend(other.funding);
    }

    /// One state write's marks from the store's answer: the row's revision after it and the state before it, `None`
    /// when the fences refused it.
    fn of(write: &StateWrite, answer: Option<(u64, AccountState)>) -> Marks {
        let StateWrite::AccountState {
            account_id,
            state,
            generations,
            cause,
            detail,
            marked_ordinal,
        } = write
        else {
            return Marks::default();
        };
        let funding = (*state == AccountState::FundingRequired)
            .then(|| FundingWritten {
                account_id: account_id.clone(),
                incarnation: generations.incarnation,
                // An unstamped mark, a superseded verdict's, names no entry: an account's ordinals start at 1, so
                // no entry carries the ordinal 0 and `funding_written` credits nothing for it.
                ordinal: marked_ordinal.unwrap_or(0),
                revision: answer.map(|(revision, _)| revision),
            })
            .into_iter()
            .collect();
        let Some((revision, before)) = answer else {
            return Marks {
                funding,
                ..Marks::default()
            };
        };
        Marks {
            landed: true,
            funding,
            moved: (before != *state)
                .then(|| MovedState {
                    account_id: account_id.clone(),
                    state: *state,
                    incarnation: generations.incarnation,
                    revision,
                    cause: *cause,
                    detail: detail.clone(),
                })
                .into_iter()
                .collect(),
        }
    }
}

/// The writer task's own state between wakes.
struct Writer {
    store: Arc<Store>,
    figures: Arc<WriterShared>,
    /// The memory has already moved when a rekey fails, and only the next landing of the same spelling would
    /// write it again; one more try at the next wake covers a passing failure without letting a write the store
    /// keeps refusing hold up every later one.
    rekey: Option<Box<RekeyWrite>>,
    /// The writes a database-wide failure left unapplied, in order: tried once more at the next wake, ahead of
    /// anything newer, which the purge tick's write brings within `purge_interval` at the latest; a second
    /// database-wide failure drops them with the error line.
    remainder: Option<Vec<StateWrite>>,
}

impl Writer {
    /// Lands what an earlier wake left to try again, then `batch`, and answers what their account-state marks did.
    async fn wake(&mut self, batch: Vec<StateWrite>) -> Marks {
        let mut marks = self.retry().await;
        marks.absorb(self.land(batch, false).await);
        marks
    }

    /// The refused rekey's one more try, then the unapplied remainder's.
    async fn retry(&mut self) -> Marks {
        if let Some(rekey) = self.rekey.take() {
            retry_rekey(&self.store, rekey).await;
        }
        match self.remainder.take() {
            Some(remainder) => self.land(remainder, true).await,
            None => Marks::default(),
        }
    }

    /// `retried` is whether `batch` is an earlier wake's remainder, which a second failure drops.
    async fn land(&mut self, batch: Vec<StateWrite>, retried: bool) -> Marks {
        let store = self.store.clone();
        let size = batch.len();
        match tokio::task::spawn_blocking(move || land(&store, batch)).await {
            Ok(Landed {
                marks,
                refused,
                skipped,
                stopped,
                left,
                rekey,
                remainder,
            }) => {
                if let Some(stopped) = stopped {
                    self.figures.failed_batches.fetch_add(1, Ordering::Relaxed);
                    if retried {
                        tracing::error!(
                            error = %stopped,
                            refused = refused.as_ref().map(tracing::field::display),
                            batch = size,
                            skipped,
                            left,
                            "a database-wide failure left {left} of {size} retried routing state writes \
                             unapplied, after {skipped} refused, so they are dropped"
                        );
                    } else {
                        tracing::error!(
                            error = %stopped,
                            refused = refused.as_ref().map(tracing::field::display),
                            batch = size,
                            skipped,
                            left,
                            "a database-wide failure left {left} of {size} routing state writes unapplied, \
                             after {skipped} refused, so they are tried once more at the next wake"
                        );
                        self.remainder = Some(remainder);
                    }
                } else if let Some(refused) = refused {
                    tracing::error!(
                        error = %refused,
                        batch = size,
                        skipped,
                        "{skipped} of {size} routing state writes failed and were skipped"
                    );
                }
                if let Some(rekey) = rekey {
                    // A wake lands its remainder and then its batch, and keeps one refused rekey to retry: the
                    // newer, which for one spelling is the latest resolution.
                    if let Some(replaced) = self.rekey.replace(rekey) {
                        tracing::warn!(
                            spelling = %replaced.resolution.spelling,
                            dated_id = %replaced.resolution.dated_id,
                            "a refused model resolution's rekey is dropped: a later one of this wake replaces it"
                        );
                    }
                }
                marks
            }
            Err(error) => {
                tracing::error!(%error, batch = size, "a routing state write panicked, its batch is lost");
                Marks::default()
            }
        }
    }
}

async fn retry_rekey(store: &Arc<Store>, rekey: Box<RekeyWrite>) {
    let store = store.clone();
    let spelling = rekey.resolution.spelling.clone();
    match tokio::task::spawn_blocking(move || store.rekey_resolution(&rekey)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            tracing::error!(%error, %spelling, "a model resolution's rekey failed again and is dropped")
        }
        Err(error) => {
            tracing::error!(%error, %spelling, "a model resolution's rekey panicked and is dropped")
        }
    }
}

/// One transaction for the wake's batch. A refusal rolls the whole of it back, and the batch is replayed one write
/// per commit, so the refused write is the only one lost.
fn land(store: &Store, batch: Vec<StateWrite>) -> Landed {
    let size = batch.len();
    match store.write_routing(|tx| apply_in(tx, &batch)) {
        Ok(marks) => Landed {
            marks,
            refused: None,
            skipped: 0,
            stopped: None,
            left: 0,
            rekey: None,
            remainder: Vec::new(),
        },
        Err(error) => {
            let landed = replay(store, batch);
            // A replay that met no refusal says nothing about why the transaction failed: an outside holder of
            // the file's lock or a disk that failed once.
            if landed.refused.is_none() && landed.stopped.is_none() {
                tracing::warn!(
                    %error,
                    batch = size,
                    "a wake's routing state transaction failed and its replay landed every write"
                );
            }
            landed
        }
    }
}

fn replay(store: &Store, batch: Vec<StateWrite>) -> Landed {
    let size = batch.len();
    let mut marks = Marks::default();
    let mut refused = None;
    let mut skipped = 0;
    let mut stopped = None;
    let mut left = 0;
    let mut refused_rekeys = Vec::new();
    let mut remainder = Vec::new();
    let mut writes = batch.into_iter().enumerate();
    while let Some((index, write)) = writes.next() {
        match store.write_routing(|tx| apply_in(tx, std::slice::from_ref(&write))) {
            Ok(write_marks) => {
                marks.absorb(write_marks);
                // The rekey's upsert carries no generation check, so retrying a refused one after a later rekey
                // of its spelling landed would put the older mapping back and restore the rows the later one moved.
                if let StateWrite::Rekey(landed) = &write {
                    let spelling = &landed.resolution.spelling;
                    refused_rekeys.retain(|refused: &RekeyWrite| {
                        let superseded = &refused.resolution.spelling == spelling;
                        if superseded {
                            tracing::info!(
                                %spelling,
                                "a refused model resolution's rekey is dropped: a later one of its spelling landed"
                            );
                        }
                        !superseded
                    });
                }
            }
            // Every write after this one would wait out the same lock or meet the same disk, so the rest of the
            // wake is given up at once and handed back whole, its rekeys in their places, for the writer's one
            // more try; a rekey among them joins no retry of its own, or it would be tried twice.
            Err(failure) if failure.is_database_wide() => {
                left = size - index;
                stopped = Some(failure);
                remainder.extend(std::iter::once(write).chain(writes.map(|(_, write)| write)));
                break;
            }
            Err(refusal) => {
                skipped += 1;
                refused.get_or_insert(refusal);
                if let StateWrite::Rekey(rekey) = write {
                    refuse_rekey(&mut refused_rekeys, rekey);
                }
            }
        }
    }
    Landed {
        marks,
        refused,
        skipped,
        stopped,
        left,
        // One retry per wake, as the writer's `rekey` holds: the first refused rekey still standing; any after it
        // is dropped.
        rekey: refused_rekeys.into_iter().next().map(Box::new),
        remainder,
    }
}

/// The newest refused rekey of a spelling is the latest resolution, so it replaces an earlier refused one rather
/// than queueing behind it.
fn refuse_rekey(refused_rekeys: &mut Vec<RekeyWrite>, rekey: RekeyWrite) {
    refused_rekeys.retain(|earlier| earlier.resolution.spelling != rekey.resolution.spelling);
    refused_rekeys.push(rekey);
}

/// Reports what the batch's account-state marks did, the one write here that the registry snapshot has to be
/// rebuilt from.
fn apply_in(tx: &mut RoutingTx<'_>, batch: &[StateWrite]) -> Result<Marks, StoreError> {
    let mut marks = Marks::default();
    for write in batch {
        match write {
            StateWrite::AccountState {
                account_id,
                state,
                generations,
                cause,
                detail,
                ..
            } => {
                let answer = tx.set_state_if_generations(
                    account_id,
                    *state,
                    *cause,
                    generations.incarnation,
                    generations.lifecycle,
                    generations.credential,
                    detail.as_deref(),
                )?;
                marks.absorb(Marks::of(write, answer));
            }
            StateWrite::DeleteAffinity(keys) => {
                tx.delete_affinity(keys)?;
            }
            StateWrite::DeleteCooldown(account_id, scope) => {
                tx.delete_cooldown(account_id, scope)?;
            }
            StateWrite::DeleteLapsedAgent(key) => tx.delete_lapsed_agent(key)?,
            StateWrite::DeletePin(key) => {
                tx.delete_pin(key)?;
            }
            StateWrite::DeleteWindow {
                account_id,
                window,
                incarnation,
            } => {
                tx.delete_window(account_id, window, *incarnation)?;
            }
            StateWrite::PurgeModelWeekHours { before } => {
                tx.purge_model_week_hours_before(*before)?;
            }
            StateWrite::PurgeShedRounds { before } => {
                tx.purge_shed_rounds_before(*before)?;
            }
            StateWrite::PurgeStaleWindows => {
                tx.purge_stale_windows()?;
            }
            StateWrite::Rekey(rekey) => tx.rekey_resolution(rekey)?,
            StateWrite::ReplaceThinkingBinding(row) => {
                tx.replace_thinking_binding(row)?;
            }
            StateWrite::SetOrganization {
                account_id,
                incarnation,
                organization,
            } => tx.set_organization(account_id, *incarnation, organization)?,
            StateWrite::ShedRound {
                pool_id,
                account_id,
                incarnation,
                round_at,
            } => tx.replace_shed_round(pool_id, account_id, *incarnation, *round_at)?,
            StateWrite::UpsertAffinity(rows) => tx.upsert_affinity(rows)?,
            StateWrite::UpsertCooldown(row) => tx.upsert_cooldown(row)?,
            StateWrite::UpsertCredits(row) => {
                tx.upsert_credits(row)?;
            }
            StateWrite::UpsertLapsedAgent(row) => tx.upsert_lapsed_agent(row)?,
            StateWrite::UpsertModelWeekHour(row) => {
                tx.upsert_model_week_hour(row)?;
            }
            StateWrite::UpsertOverage(row) => {
                tx.upsert_overage(row)?;
            }
            StateWrite::UpsertPin(row) => tx.upsert_pin(row)?,
            StateWrite::UpsertWindow(row) => {
                tx.upsert_window(row)?;
            }
            StateWrite::UpsertWindowSet(row) => {
                tx.upsert_window_set(row)?;
            }
        }
    }
    Ok(marks)
}

/// Closes the mailbox under the pending lock, so a reading pended from here on waits for the final drain rather than
/// sending a marker the closed mailbox would refuse.
fn close_mailbox(pending: &Pending, rx: &mut mpsc::Receiver<Command>) {
    let mut pending = pending.lock().expect(PENDING_POISONED);
    pending.mailbox = Mailbox::Closing;
    rx.close();
}

/// The pending map's last take: a reading after it lands nowhere and counts as dropped.
fn take_final(pending: &Pending) -> BTreeMap<CoalesceKey, Report> {
    let mut pending = pending.lock().expect(PENDING_POISONED);
    pending.mailbox = Mailbox::Closed;
    std::mem::take(&mut pending.readings)
}

/// The rows a completed answer wrote, for the decision that selected it.
fn cache_map_written(report: &AffinityReport, rows: &[AffinityRow]) -> RouterEvent {
    let entries = rows
        .iter()
        .map(|row| CacheMapEntry {
            tier: row.chain.as_str(),
            depth: row.depth,
            prefix_tokens: row.prefix_tokens,
            ttl_ms: row.ttl_ms,
            account_id: row.account_id.clone(),
        })
        .collect();
    RouterEvent::CacheMapWritten {
        request_id: report.request_id.clone(),
        seq: report.seq,
        attempt: report.attempt,
        entries,
        at: report.now,
    }
}

/// The `mark_cleared` of a pin that left its account, when its mark stood: `moved` for a live pin a placement replaced
/// on another account, `released` for a pin that left without a move (a release, an expiry, a fail-over's invalidation
/// or a rekey's merge the row lost). `None` for an unmarked pin.
fn cleared_mark(
    row: &PinRow,
    reason: &'static str,
    pool_id: Option<String>,
    at: i64,
) -> Option<RouterEvent> {
    standing_mark(row).map(|mark| {
        RouterEvent::mark_cleared(
            row.account_id.clone(),
            row.key(),
            mark_cleared_of(mark, reason, None),
            pool_id,
            at,
        )
    })
}

/// `cleared_mark`'s `released` mark under the pool `snapshot` holds for the row's key, the pool of an event outside a
/// selection.
fn released_mark(snapshot: &RegistrySnapshot, row: &PinRow, at: i64) -> Option<RouterEvent> {
    cleared_mark(row, "released", key_pool_id(snapshot, &row.key_id), at)
}

/// The fit of a move's destination as the decision's candidate table holds it: what the move's gate read there, or
/// the fresh placement's fit for a fail-over's landing and for a replaced live pin's move. `None` throughout for a
/// member the table does not list.
fn destination_fit(
    record: &DecisionRecord,
    account_id: &str,
) -> (Option<&'static str>, Option<i64>, Option<String>) {
    record
        .candidates
        .iter()
        .find(|candidate| candidate.account_id == account_id)
        .map_or((None, None, None), |candidate| {
            (
                candidate.fit,
                candidate.runway_ms,
                candidate.binding.clone(),
            )
        })
}

/// Whether a reading at `now` naming `reset` is in the cycle of a wall `announced` as `(reset, at)` on `window`. Two
/// named resets are one within `RESET_SLACK_MS`, as `announce_reset` compares them. A reading with none over a wall
/// announced with a reset is of that reset's cycle at or before the reset, with the same slack past it, and of another
/// cycle after. A wall announced with none was in a window open past its stored reset, which opened by `at` and runs
/// the window's length at most, so a reset inside that length after `at` names it, and a second reading with none
/// inside it is the same open window. Both bounds, the named reset's and the reading with none, take the same slack,
/// since the request that opened the window can reach the upstream after `at`.
fn same_cycle(announced: (Option<i64>, i64), reset: Option<i64>, now: i64, window: &str) -> bool {
    let (announced_reset, at) = announced;
    let open_until = at.saturating_add(window_length_ms(window));
    let bound = open_until.saturating_add(RESET_SLACK_MS);
    match (announced_reset, reset) {
        (Some(announced), Some(reset)) => same_reset(announced, reset),
        (None, Some(reset)) => at <= reset && reset <= bound,
        (None, None) => now <= bound,
        (Some(announced), None) => now <= announced.saturating_add(RESET_SLACK_MS),
    }
}

/// The reset `reading` stands under: its own, or where it names none and was taken before `stored`'s reset passed,
/// the stored one's, since such a reading is of the stored reset's cycle. A reading with none taken past the stored
/// reset is another cycle, as `window_edges` reads that reset passed.
fn reset_under(stored: Option<&WindowReading>, reading: &WindowReading) -> Option<i64> {
    match (reading.reset, stored.and_then(|stored| stored.reset)) {
        (None, Some(stored_reset)) if reading.observed_at < stored_reset => Some(stored_reset),
        (reset, _) => reset,
    }
}

/// Whether `reading` stands under `reset` with no reset passed between: it names one `same_reset` reads as `reset`, or
/// names none and was taken before it.
fn stands_under(reset: i64, reading: &WindowReading) -> bool {
    match reading.reset {
        Some(named) => same_reset(reset, named),
        None => reading.observed_at < reset,
    }
}

/// A pin event as the decision names it: a move with its reason, an expiry with the first reason the task read
/// against the pin.
fn pin_event_facts(event: &RouterEvent) -> Option<PinEventFacts> {
    let (kind, reason) = match event {
        RouterEvent::PinCreated { .. } => (PIN_CREATED, None),
        RouterEvent::PinMigrated { reason, .. } => (PIN_MIGRATED, Some(reason.clone())),
        RouterEvent::PinExpired { reasons, .. } => {
            (PIN_EXPIRED, reasons.first().map(|r| r.to_string()))
        }
        _ => return None,
    };
    Some(PinEventFacts { kind, reason })
}

/// The members of `pool_id` in account order, each with its projection per plan window and its Pace score at `now`
/// under that pool's settings: the windows from one `projections_of` read on the achieved burn and one on the demand,
/// so each window is built once per read, the score and the Fable reservation from `pace_of` on `seven_day`, the
/// window Pace reads for a model without a week of its own, the figure of the Fable line from `fable_figure`, the
/// slow-down entry in force, which the last pinned selection on the account wrote, the selector's obstacle on the
/// account and the member's budgets. The fits a fresh placement reads on each member come from `fresh_fit` over the
/// pool's `fresh_prior`, read once for the pool, one fit under the base regime, read with no entrypoint, and one for
/// each named regime that `RoutingState::regimes` names at `now`, read with the regime's first entrypoint: one read on
/// a request whose model draws no week of its own gives the member's word under the regime, its runway and the words
/// of the shared windows, and each model week the account holds a reading of takes its word from a read on that week's
/// model. So a line reads on each window as it binds the request of that window's read: the Fable line on `seven_day`
/// alone, and the ceiling line on a model week for a request of its model. A window joins the projection where the
/// base regime's read gives it a word. Each window's runway to its ceiling comes from `runway`, as a pin's does. Empty
/// for a pool the snapshot does not hold.
fn projections(
    state: &RoutingState,
    snapshot: &RegistrySnapshot,
    pool_id: &str,
    now: i64,
    fallback_ms: i64,
) -> Vec<AccountProjection> {
    let Some(pool) = snapshot.pool(pool_id) else {
        return Vec::new();
    };
    let mut members: Vec<&str> = snapshot
        .members(pool_id)
        .iter()
        .map(|m| m.account_id.as_str())
        .collect();
    members.sort();
    members.dedup();
    let prior = fresh_prior(state, snapshot, pool, now);
    let regimes = state.regimes(now);
    let affinity_handle = state.affinity();
    let affinity = affinity_handle.read().expect("affinity lock poisoned");
    let memo = ProjectionMemo::default();
    members
        .into_iter()
        .map(|account_id| {
            let incarnation = snapshot.incarnation(account_id).unwrap_or(0);
            let tier = snapshot.priced_tier(account_id).unwrap_or_default();
            let end = account_end(snapshot, account_id, now);
            let achieved = projections_of(
                state,
                snapshot,
                pool,
                account_id,
                tier,
                now,
                BurnRead::Achieved,
                None,
            );
            let demands = memo.projections(pool, account_id, || {
                projections_of(
                    state,
                    snapshot,
                    pool,
                    account_id,
                    tier,
                    now,
                    BurnRead::Demand,
                    None,
                )
            });
            let fit_under =
                |regime: Option<String>, entrypoints: Vec<String>, entrypoint: Option<&str>| {
                    // The empty id names no model family, so the read draws the shared windows alone and a model week
                    // moves neither the member's word nor its runway.
                    let shared = fresh_fit(
                        state, snapshot, &affinity, pool, &prior, account_id, "", entrypoint, now,
                        &memo,
                    );
                    let fit = member_fit(&shared);
                    let runway_ms = shared.rung_runway_ms(fit);
                    let mut words = shared.words;
                    // A week's family is a model id that `model_week` matches to that week, so the read draws it.
                    for &(family, week) in MODEL_WINDOWS {
                        if !achieved.contains_key(week) {
                            continue;
                        }
                        let read = fresh_fit(
                            state, snapshot, &affinity, pool, &prior, account_id, family,
                            entrypoint, now, &memo,
                        );
                        if let Some(&word) = read.words.get(week) {
                            words.insert(week.to_string(), word);
                        }
                    }
                    RegimeFit {
                        regime,
                        entrypoints,
                        fit: fit.as_str(),
                        runway_ms,
                        windows: words
                            .into_iter()
                            .map(|(window, word)| (window, word.as_str()))
                            .collect(),
                    }
                };
            let base_fit = fit_under(None, Vec::new(), None);
            let regime_fits: Vec<RegimeFit> = regimes
                .iter()
                .map(|(regime, entrypoints)| {
                    fit_under(
                        Some(regime.clone()),
                        entrypoints.clone(),
                        entrypoints.first().map(String::as_str),
                    )
                })
                .collect();
            let windows = all_plan_windows()
                .filter_map(|window| {
                    let projection = achieved.get(window)?;
                    let demand = demands.get(window)?;
                    if !base_fit.windows.contains_key(window) {
                        return None;
                    }
                    let line = ceiling(pool, window);
                    Some((
                        window.to_string(),
                        WindowProjection {
                            predicted: projection.predicted,
                            projection: projection.at_horizon,
                            horizon: projection.horizon,
                            wall: projection.reset.into_iter().chain(end).min(),
                            burn: projection.burn * 3_600.0,
                            demand: demand.burn * 3_600.0,
                            ceiling: line,
                            runway_ms: runway(
                                projection.predicted,
                                &projection.banded,
                                line,
                                now,
                                projection.reset,
                                end,
                            ),
                        },
                    ))
                })
                .collect();
            let pace = pace_of(
                state,
                snapshot,
                pool,
                account_id,
                incarnation,
                SEVEN_DAY,
                now,
                None,
            );
            AccountProjection {
                account_id: account_id.to_string(),
                windows,
                pace_score: pace.score,
                fable_reservation: pace.fable_reservation,
                fable_line: fable_figure(state, snapshot, account_id, now),
                line: closed_at(state, snapshot, pool, account_id, SEVEN_DAY, now)
                    .map(|closed| closed.line),
                slow_down: state
                    .slow_down_in_force(pool, account_id, now)
                    .map(|entry| AccountSlowDown {
                        factor: entry.factor,
                        speed: entry.speed,
                        span: entry.slowed_since.map(|since| SlowDownSpan {
                            since,
                            ramp: slow_down_ramp(state, pool, account_id, entry.factor, now),
                        }),
                        stretch_ms: entry.stretch_ms,
                        threshold_ms: entry.threshold_ms,
                        stretch_projection: entry.stretch_projection,
                        hold_ms: slow_down_hold_ms(pool),
                    }),
                obstacle: obstacle_on(
                    state,
                    snapshot,
                    pool,
                    account_id,
                    None,
                    &[],
                    now,
                    fallback_ms,
                ),
                base_fit,
                regime_fits,
                budget: budget_facts(state, snapshot, pool_id, account_id),
            }
        })
        .collect()
}

/// A member's word: the worst word of its shared windows in `FitWord`'s order, else the read's own verdict, which a
/// member with no reading of a shared window answers. A paid source and an untiered member give each window that
/// verdict.
fn member_fit(read: &FitRead) -> FitWord {
    [FIVE_HOUR, SEVEN_DAY]
        .into_iter()
        .filter_map(|window| read.words.get(window).copied())
        .max()
        .unwrap_or(read.verdict)
}

/// Each of `pins` with its burn decayed to `now` by its pool's burn average (the default preset's for a key whose pool
/// left the registry) and its runway on its own account under that pool, read by `standing_runway` once per pool,
/// account and set of windows, since the account's projection already holds every pin's burn and every pin drawing
/// those windows there reads the same runway. A pin whose next request the selector would move or refuse at a line
/// reads a runway of 0 on the line's window instead (`standing_line_window`), read per pin, since the pin's bind and
/// its lane decide it. Each pin reads its account's factor and realized speed from the slow-down entry in force under
/// that pool and its cycle from its pace. Its burn unit is the selector's read of its account, an overage whose
/// evidence names no reset standing for `fallback_ms` past its observation. The unit and the slow-down entry depend on
/// the account and the pool alone, so each is read once beside the runway. The set a pin's move read and its line read
/// plan among depends on the pool, the pin's model and its lane's speed alone, so `standing_eligible` builds it once
/// per pool, model and speed. A sibling's demand projection, which each move read ranks it by, depends on the pool and
/// the account alone, so the ask projects each sibling once per pool.
fn pins_standing(
    state: &RoutingState,
    snapshot: &RegistrySnapshot,
    pins: impl IntoIterator<Item = PinRow>,
    now: i64,
    fallback_ms: i64,
) -> Vec<PinStanding> {
    type Runway = Option<(Option<i64>, Option<BindingWindow>)>;
    type AccountRead = (Runway, BurnUnit, Option<PinSlowDown>);
    let mut runways: HashMap<(String, String, Vec<&'static str>), AccountRead> = HashMap::new();
    let mut eligible_sets: HashMap<(String, String, bool), Vec<Candidate>> = HashMap::new();
    let projections = ProjectionMemo::default();
    let affinity_handle = state.affinity();
    let affinity = affinity_handle.read().expect("affinity lock poisoned");
    pins.into_iter()
        .map(|pin| {
            let pool = snapshot.key_pool(&pin.key_id);
            let average_ms = pool.map_or_else(default_burn_average_ms, burn_average_ms);
            let (runway, burn_unit, slow_down) = match pool {
                Some(pool) => runways
                    .entry((
                        pool.id.clone(),
                        pin.account_id.clone(),
                        plan_windows(&pin.model).collect(),
                    ))
                    .or_insert_with(|| {
                        (
                            standing_runway(
                                state,
                                snapshot,
                                pool,
                                &pin.account_id,
                                &pin.model,
                                now,
                            ),
                            burn_unit(state, snapshot, &pin.account_id, now, fallback_ms),
                            pin_slow_down(state, pool, &pin.account_id, now),
                        )
                    })
                    .clone(),
                None => (
                    None,
                    burn_unit(state, snapshot, &pin.account_id, now, fallback_ms),
                    None,
                ),
            };
            let cycle_ms = state.pin_pace(&pin.key()).and_then(|pace| pace.cycle_ms);
            let fast = lane_is_fast(&pin.lane);
            let eligible: &[Candidate] = match pool {
                Some(pool) => eligible_sets
                    .entry((pool.id.clone(), pin.model.clone(), fast))
                    .or_insert_with(|| {
                        standing_eligible(state, snapshot, pool, &pin.model, fast, now, fallback_ms)
                    }),
                None => &[],
            };
            let line = pool.and_then(|pool| {
                standing_line_window(
                    state,
                    snapshot,
                    &affinity,
                    pool,
                    eligible,
                    &pin,
                    now,
                    fallback_ms,
                    &projections,
                )
            });
            let (runway_ms, runway_bounded, binding) = match (line, runway) {
                (Some(window), _) => (Some(0), Some(true), Some(window.to_string())),
                (None, None) => (None, None, None),
                (None, Some((runway_ms, binding))) => (
                    runway_ms,
                    Some(runway_ms.is_some()),
                    binding.map(|binding| binding.window),
                ),
            };
            let read = standing_move_read(
                state,
                snapshot,
                &affinity,
                pool,
                eligible,
                &pin,
                now,
                fallback_ms,
                &projections,
            );
            PinStanding {
                pin: decayed(pin, now, average_ms),
                burn_unit,
                runway_ms,
                runway_bounded,
                binding,
                slow_down,
                cycle_ms,
                move_read: read,
            }
        })
        .collect()
}

/// A duration in whole milliseconds, held at `i64::MAX` where the count passes it.
pub fn saturating_ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// The pin's four burn copies decayed from their last fold to `now`. Every type decays by one factor, as
/// `burn_shares` decays the share, so pricing the decayed copy equals decaying the priced one.
fn decayed(pin: PinRow, now: i64, average_ms: i64) -> PinRow {
    let Some(at) = pin.burn_at else {
        return pin;
    };
    let factor = burn_decayed(1.0, Some(at), now, average_ms);
    let scale = |burn: PinBurn| PinBurn {
        cache_read: burn.cache_read * factor,
        input: burn.input * factor,
        output: burn.output * factor,
        write_1h: burn.write_1h * factor,
        write_5m: burn.write_5m * factor,
    };
    PinRow {
        burn: scale(pin.burn),
        burn_banded: scale(pin.burn_banded),
        burn_fast: scale(pin.burn_fast),
        burn_unmetered: scale(pin.burn_unmetered),
        // A fold dated past `now` (two relays' clocks) decays nothing, so its burn stands at its own instant.
        burn_at: Some(now.max(at)),
        ..pin
    }
}

/// A standing pin's runway on its own account: per window the model draws, `runway` over `projection_of`'s banded burn
/// to the window's ceiling, the rule a window of the projections reads too. Its burn already holds the pin, so neither
/// the pin's burn nor a rewrite is added again (that is `fit_of`'s arithmetic for a destination). `Some(0)` where
/// `predicted` already reaches the ceiling, an unbounded runway (`None` with no binding window) where on every drawn
/// window the account's burn is zero or the runway reaches the earliest of the window's reset and the account's end
/// that lies ahead, since the quota resets or the account ends before the ceiling is reached, and the binding window
/// the shortest of the rest, with the facts of its projection. The outer `None` where the account projects none of the
/// drawn windows: an api_key account, a usage-based seat, or one with no reading of them.
fn standing_runway(
    state: &RoutingState,
    snapshot: &RegistrySnapshot,
    pool: &PoolRow,
    account_id: &str,
    model: &str,
    now: i64,
) -> Option<(Option<i64>, Option<BindingWindow>)> {
    let tier = snapshot.priced_tier(account_id).unwrap_or_default();
    let end = account_end(snapshot, account_id, now);
    let mut projected = false;
    let mut bounded: Vec<(i64, BindingWindow)> = Vec::new();
    let mut projections = projections_of(
        state,
        snapshot,
        pool,
        account_id,
        tier,
        now,
        BurnRead::Achieved,
        None,
    );
    for window in plan_windows(model) {
        let Some(projection) = projections.remove(window) else {
            continue;
        };
        projected = true;
        if let Some(runway_ms) = runway(
            projection.predicted,
            &projection.banded,
            ceiling(pool, window),
            now,
            projection.reset,
            end,
        ) {
            bounded.push((runway_ms, BindingWindow::of(pool, window, &projection)));
        }
    }
    projected.then(|| {
        bounded
            .into_iter()
            .min_by_key(|(runway_ms, _)| *runway_ms)
            .map_or((None, None), |(runway_ms, window)| {
                (Some(runway_ms), Some(window))
            })
    })
}

/// The slow-down entry in force on `account_id` under `pool` at `now`, as a standing pin reads it.
fn pin_slow_down(
    state: &RoutingState,
    pool: &PoolRow,
    account_id: &str,
    now: i64,
) -> Option<PinSlowDown> {
    state
        .slow_down_in_force(pool, account_id, now)
        .map(|entry| PinSlowDown {
            factor: entry.factor,
            speed: entry.speed,
            slowed: entry.slowed_since.is_some(),
        })
}

/// What `RouterHandle::session_standing` answers for the session under `key_id`, its generation and `session_id` at
/// `now`. The display pin is the main agent's pin that is not `auxiliary_only` and was used last, else the main agent's
/// record that `admits_lapsed` admits and was used last over the models. A record of a helper call is no display pin,
/// since the pin of the client's title and summary calls is used after the conversation's last turn and would put the
/// helper's model, cache and runway on the line of an idle session for the week the record lives. Nor is a record
/// whose account the snapshot no longer holds under its incarnation, whose funding and tier would be those of a deleted
/// account or of the account that took its id.
fn session_standing(
    state: &RoutingState,
    snapshot: &RegistrySnapshot,
    key_id: &str,
    key_generation: i64,
    session_id: &str,
    now: i64,
    fallback_ms: i64,
) -> SessionStanding {
    let pins: Vec<&PinRow> = state
        .pin_rows()
        .filter(|pin| {
            pin.key_id == key_id
                && pin.key_generation == key_generation
                && pin.session_id == session_id
        })
        .collect();
    let row = pins
        .iter()
        .filter(|pin| pin.agent_id == MAIN_AGENT && !pin.auxiliary_only)
        .max_by_key(|pin| (pin.last_used_at, pin.created_at, pin.model.as_str()))
        .map(|pin| DisplayRow::Live((*pin).clone()))
        .or_else(|| {
            state
                .lapsed_records()
                .filter(|record| {
                    record.key_id == key_id
                        && record.session_id == session_id
                        && record.agent_id == MAIN_AGENT
                })
                .filter(|record| admits_lapsed(record, key_generation, now))
                .filter(|record| {
                    !record.auxiliary_only
                        && snapshot
                            .holder(&record.account_id, record.incarnation)
                            .is_some()
                })
                .max_by_key(|record| (record.last_used_at, record.model.as_str()))
                .map(|record| DisplayRow::Lapsed(record.clone()))
        });
    let agents: HashSet<&str> = pins.iter().map(|pin| pin.agent_id.as_str()).collect();
    let agents_elsewhere = row.as_ref().map_or(0, |row| {
        let account_id = row.stood().account_id();
        pins.iter()
            .filter(|pin| pin.account_id != account_id)
            .map(|pin| pin.agent_id.as_str())
            .collect::<HashSet<_>>()
            .len()
    });
    let display = row.map(|row| {
        let (own, moves) = session_runways(state, snapshot, row.stood(), now, fallback_ms);
        let (slow_down, hold_until, last_request) = match &row {
            DisplayRow::Live(pin) => (
                snapshot
                    .key_pool(&pin.key_id)
                    .and_then(|pool| pin_slow_down(state, pool, &pin.account_id, now)),
                // A wait that the client abandoned gets no next selection to take the hold off, so its end bounds it.
                state
                    .reset_hold(&pin.key())
                    .map(|hold| hold.until)
                    .filter(|until| *until > now),
                state.last_request(&pin.key()),
            ),
            DisplayRow::Lapsed(_) => (None, None, None),
        };
        DisplayPin {
            row,
            slow_down,
            hold_until,
            own,
            moves,
            last_request,
        }
    });
    SessionStanding {
        display,
        agents: agents.len(),
        agents_elsewhere,
    }
}

impl DisplayRow {
    fn stood(&self) -> Stood<'_> {
        match self {
            DisplayRow::Live(pin) => Stood::Row(pin),
            DisplayRow::Lapsed(record) => Stood::Lapsed(record),
        }
    }
}

/// The runway of the pin or the record on its own account and after a move to each other eligible account.
///
/// The candidates are `standing_eligible`'s set for the pool of the key, the model and the lane's speed, the standard
/// lane for a record, without the row's own account. A live pin's own runway is the one `pins_standing` answers: 0 on
/// the line's window where `standing_line_window` names one, else `standing_runway`'s, and an account that projects
/// none of the model's windows reads unbounded with no window, as `pins_standing` reads it. A live pin reads each
/// candidate as `standing_move_read` shapes its reads, with its own figures under `Judge::Move`. A record reads its own
/// account and each candidate as the selector reads it for the agent's next request, with the record's figures over
/// the pool's fresh prior under `Judge::Placement`, and its own runway is `None` where its account left the eligible
/// set. Each read of a candidate is 0 on the line's window where `line_zeroes` names one under the read's judge, and
/// `granted_runway`'s otherwise. The line read of a record's own account takes the request as one of the class `hold`
/// where the record's bind is of that class. A key whose pool left the registry has no candidates.
fn session_runways(
    state: &RoutingState,
    snapshot: &RegistrySnapshot,
    row: Stood<'_>,
    now: i64,
    fallback_ms: i64,
) -> (Option<OwnRunway>, Vec<MoveRunway>) {
    let unbounded = OwnRunway {
        runway_ms: None,
        window: None,
    };
    let (key_id, account_id, model, fast) = match row {
        Stood::Row(pin) => (
            pin.key_id.as_str(),
            pin.account_id.as_str(),
            pin.model.as_str(),
            lane_is_fast(&pin.lane),
        ),
        Stood::Lapsed(record) => (
            record.key_id.as_str(),
            record.account_id.as_str(),
            record.model.as_str(),
            false,
        ),
    };
    let Some(pool) = snapshot.key_pool(key_id) else {
        let own = matches!(row, Stood::Row(_)).then_some(unbounded);
        return (own, Vec::new());
    };
    let mut eligible = standing_eligible(state, snapshot, pool, model, fast, now, fallback_ms);
    eligible.sort_by(|a, b| a.account_id.cmp(&b.account_id));
    let prior = match row {
        Stood::Row(_) => Vec::new(),
        Stood::Lapsed(_) => fresh_prior(state, snapshot, pool, now),
    };
    let (request, figures, judge) = match row {
        Stood::Row(pin) => (standing_request(pin, now), Figures::Pin(pin), Judge::Move),
        Stood::Lapsed(record) => (
            lapsed_request(record, now),
            Figures::Lapsed(record, &prior),
            Judge::Placement,
        ),
    };
    let memo = ProjectionMemo::default();
    let affinity_handle = state.affinity();
    let affinity = affinity_handle.read().expect("affinity lock poisoned");
    let ctx = ReadContext {
        affinity: &affinity,
        memo: Some(&memo),
        snapshot,
        state,
    };
    let read = |request: &SelectRequest, candidate: &str| match line_zeroes(
        state, snapshot, pool, request, candidate, &eligible, judge, now,
    ) {
        Some(window) => (Some(0), Some(window.to_string())),
        None => granted_runway(ctx, pool, request, figures, candidate, now, judge),
    };
    let binding = |window: &str| {
        let tier = snapshot.priced_tier(account_id).unwrap_or_default();
        let projection = projection_of(
            state,
            snapshot,
            pool,
            account_id,
            tier,
            window,
            now,
            BurnRead::Achieved,
        )?;
        Some(BindingWindow::of(pool, window, &projection))
    };
    let own = match row {
        Stood::Row(pin) => Some(
            match standing_line_window(
                state,
                snapshot,
                &affinity,
                pool,
                &eligible,
                pin,
                now,
                fallback_ms,
                &memo,
            ) {
                Some(window) => OwnRunway {
                    runway_ms: Some(0),
                    window: binding(window),
                },
                None => standing_runway(state, snapshot, pool, account_id, model, now).map_or(
                    unbounded,
                    |(runway_ms, window)| OwnRunway { runway_ms, window },
                ),
            },
        ),
        Stood::Lapsed(record) => eligible
            .iter()
            .any(|candidate| candidate.account_id == account_id)
            .then(|| {
                // `run` sends the next request of a session that the record's bind holds to the recorded account.
                let held = record.held().then(|| SelectRequest {
                    portability: Portability::Hold,
                    ..request.clone()
                });
                let (runway_ms, window) = read(held.as_ref().unwrap_or(&request), account_id);
                OwnRunway {
                    runway_ms,
                    window: window.and_then(|window| binding(&window)),
                }
            }),
    };
    let moves = eligible
        .iter()
        .map(|candidate| candidate.account_id.as_str())
        .filter(|candidate| *candidate != account_id)
        .map(|candidate| MoveRunway {
            account_id: candidate.to_string(),
            runway_ms: read(&request, candidate).0,
        })
        .collect();
    (own, moves)
}

/// The end of the reset hold `hold` at the selection of `request`, the request that waited. The relay appends the wait
/// that it measured at the count of holds that the request carried when the hold stood, and it selects again with no
/// entry for a wait that it skipped, so the period held one request where the entry at that count is a reset's.
fn reset_ended(hold: ResetHold, request: &SelectRequest) -> PinActionKind {
    let waited = request
        .holds
        .get(hold.holds)
        .filter(|entry| entry.reason == HoldReason::Reset);
    PinActionKind::HoldEnded {
        reason: HoldReason::Reset,
        window: hold.window,
        requests: u64::from(waited.is_some()),
        waited_ms: waited.map_or(0, |entry| i64::try_from(entry.held_ms).unwrap_or(i64::MAX)),
        from: hold.since,
        to: request.now,
    }
}

/// The end at `to` of a pin's slow-down period, the span that `totals` count.
fn slow_down_ended(totals: SlowDownTotals, to: i64) -> PinActionKind {
    PinActionKind::HoldEnded {
        reason: HoldReason::SlowDown,
        window: FIVE_HOUR.to_string(),
        requests: totals.requests,
        waited_ms: totals.held_ms,
        from: totals.since,
        to,
    }
}

impl Task {
    fn snapshot(&self) -> Arc<RegistrySnapshot> {
        current(&self.snapshot)
    }

    /// A send with no receiver is an error and means nothing: the loop must never depend on anyone listening.
    fn emit(&self, event: RouterEvent) {
        let _ = self.events.send(event);
    }

    /// The slow-down span edges the state recorded, one event each, and the spans whose factor has read 1 for the
    /// wait by `now`. Each edge starts or ends the slow-down period of each conversation pin of a main agent that stands
    /// on the account under a key of the edge's pool. A start leaves the pins' totals as they stand, since the selection
    /// that opened the span can hold its own request ahead of this drain, and an end takes the totals of its own span.
    fn slow_down_edges(&mut self, now: i64) {
        for (pool_id, account_id, edge) in self.state.take_slow_down_edges(now) {
            let snapshot = self.snapshot();
            let keys: Vec<PinKey> = self
                .state
                .pins_on(&account_id, &|pin| {
                    pin.agent_id == MAIN_AGENT
                        && !pin.auxiliary_only
                        && snapshot
                            .key(&pin.key_id)
                            .is_some_and(|key| key.pool_id == pool_id)
                })
                .into_iter()
                .map(PinRow::key)
                .collect();
            for key in keys {
                let kind = match &edge {
                    SlowDownEdge::Started { .. } => PinActionKind::HoldStarted {
                        reason: HoldReason::SlowDown,
                        window: FIVE_HOUR.to_string(),
                        until: None,
                    },
                    SlowDownEdge::Ended {
                        since, duration_ms, ..
                    } => slow_down_ended(
                        self.state.take_slow_down_totals(&key, *since),
                        since + duration_ms,
                    ),
                };
                self.announce(&key, now, vec![kind]);
            }
            self.emit(match edge {
                SlowDownEdge::Started {
                    factor,
                    stretch_ms,
                    threshold_ms,
                    demand,
                    reset,
                } => RouterEvent::SlowDownStarted {
                    account_id,
                    pool_id,
                    factor,
                    stretch_ms,
                    threshold_ms,
                    demand,
                    reset,
                    at: now,
                },
                SlowDownEdge::Ended {
                    since,
                    duration_ms,
                    factor_min,
                    held_ms,
                    holds,
                } => RouterEvent::SlowDownEnded {
                    account_id,
                    pool_id,
                    since,
                    duration_ms,
                    factor_min,
                    held_ms,
                    holds,
                    at: now,
                },
            });
        }
    }

    /// The decision of a request the relay refused before asking for a selection, built on the current snapshot.
    fn record_refusal(&self, request: &RefusedRequest, refusal: &RefusalFacts) {
        let snapshot = self.snapshot();
        let (record, summary) = DecisionRecord::refused(request, &snapshot, refusal);
        self.emit(RouterEvent::Decision {
            summary: Arc::new(summary),
            record: Arc::new(record),
            at: request.at,
        });
    }

    /// One transition per account-state row the writer moved, with the cause the write stored.
    fn state_moved(&self, rows: Vec<MovedState>) {
        let at = (self.clock)();
        for row in rows {
            self.emit(RouterEvent::AccountStateChanged {
                account_id: row.account_id,
                to: row.state,
                incarnation: row.incarnation,
                revision: row.revision,
                cause: row.cause,
                detail: row.detail,
                at,
            });
        }
    }

    /// Answers a request the current registry refuses before the engine runs, its decision emitted first.
    fn refuse(
        &self,
        request: &SelectRequest,
        refusal: Refusal,
        reply: oneshot::Sender<SelectAnswer>,
    ) {
        self.record_refusal(&RefusedRequest::from(request), &refusal.facts());
        let _ = reply.send(SelectAnswer {
            result: SelectResult::Refused(refusal),
            cancel: CancellationToken::new(),
            ticket: None,
            funding_ordinal: None,
        });
    }

    /// Dropping the sender ends the writer's loop; waiting on `writer_done` is what makes an acknowledged pin or
    /// cooldown durable before the process exits.
    async fn drain_writer(&mut self) {
        if !self.deferred.is_empty() {
            let backlog = self.deferred.take();
            // Awaited: the channel is bounded and the writer is still draining it, so the backlog takes the next
            // slot it frees, and a shutdown after a full channel still lands every acknowledged pin and cooldown.
            self.writer_status.depth.fetch_add(1, Ordering::Relaxed);
            if let Err(mpsc::error::SendError(lost)) = self.writer.send(backlog).await {
                self.writer_status.depth.fetch_sub(1, Ordering::Relaxed);
                let rekeys = lost
                    .iter()
                    .filter(|write| matches!(write, StateWrite::Rekey(_)))
                    .count();
                tracing::warn!(
                    rows = lost.len() - rekeys,
                    rekeys,
                    "the routing state writer has stopped, so the writes held in memory are lost"
                );
            }
            // Cleared whatever the send did: the loop is leaving, and nothing is held for it any more.
            self.writer_status.deferred.store(0, Ordering::Relaxed);
            self.writer_status.degraded.store(false, Ordering::Relaxed);
        }
        let (tx, _) = mpsc::channel::<Vec<StateWrite>>(1);
        let writer = std::mem::replace(&mut self.writer, tx);
        drop(writer);
        if let Some(done) = self.writer_done.take() {
            let _ = done.await;
        }
    }

    async fn handle(&mut self, command: Command) {
        match command {
            Command::Select { mut request, reply } => {
                let snapshot = self.snapshot();
                // Keyed on the dated id from the first request after a resolution lands, so a fresh pin and a
                // fresh cooldown never start a second life under the spelling the resolution just retired.
                request.canonical_model =
                    self.state.canonical(&request.canonical_model).to_string();
                // The lane's model part with it: admitted before the resolution, the lane still names the spelling
                // the pin was relaned from, and would read that pin as another cache.
                request.lane = self.state.canonical_lane(&request.lane);
                if request.revision < snapshot.revision {
                    // The registry moved after admission: the key, the pool and the candidates are re-derived from what
                    // is current, and a request the current registry would refuse is refused.
                    match rederived(&snapshot, &request, (self.clock)()) {
                        Ok(candidates) => {
                            request.candidates = candidates;
                            request.revision = snapshot.revision;
                        }
                        Err(refusal) => {
                            self.refuse(&request, refusal, reply);
                            return;
                        }
                    }
                }
                let pin_key = request.pin_key();
                // Read ahead of the clear below, which leaves the row unmarked for the selection. A request held once
                // finds the row cleared by its first pass, so the fact rides on the hold.
                let row = self.state.pin(&pin_key);
                request.pin_ended = row.is_some_and(|row| row.ended)
                    || request.holds.iter().any(|hold| hold.pin_ended);
                request.keepalive_stopped = row.is_some_and(|row| row.keepalive_stopped)
                    || request.holds.iter().any(|hold| hold.keepalive_stopped);
                // The agent's own request is its return, cleared ahead of the round it may run so that round walks the
                // pin. A probe replays a request and a classifier call judges a turn, the ended one among them, so
                // neither is a return.
                let cleared = !(request.probe.is_some() || request.classifier)
                    && self.state.clear_ended(&pin_key);
                let before = self.state.pin(&pin_key).cloned();
                // Read ahead of the selection, which takes the record it places from. The landing reads it only where
                // no row stood under the key.
                let lapsed = if before.is_none() {
                    lapsed_record(&self.state, &pin_key, request.key_generation, request.now)
                        .cloned()
                } else {
                    None
                };
                // A failover inside its window, or a deleted account's pin that would still stand, lands on the row its
                // source lost: the selection prices the session's own burn and names the cause on the record. A key
                // that holds a pin again is no landing, and neither is the client's classifier call, which holds no
                // pin and lands no session though its key can be the conversation's. The entry stays until a selection
                // lands the session, so a held one leaves it for the next.
                request.failed_over = self
                    .invalidated
                    .get(&pin_key)
                    .filter(|_| before.is_none() && !request.classifier)
                    .filter(|entry| entry.within(request.now, &snapshot))
                    .map(|entry| FailedOver {
                        from_account_id: entry.row.account_id.clone(),
                        reason: entry.reason(),
                        row: entry.row.clone(),
                        cause: entry.cause(),
                    });
                // Both read ahead of the selection, which takes the row that it moves off the account with the row's
                // memory, and which can stand a reset hold of its own for this request. The span is the entry's as
                // written: behind the reset of its window the entry is out of force, and its span stays open until a
                // write or the purge ends it for the pins that still stand on the account.
                let reset_end = self.state.take_reset_hold(&pin_key, &request.request_id);
                let span_left = before
                    .as_ref()
                    .filter(|_| request.agent_id == MAIN_AGENT)
                    .and_then(|row| {
                        let pool = snapshot.key_pool(&row.key_id)?;
                        let since = self
                            .state
                            .slow_down_state(&pool.id, &row.account_id)?
                            .slowed_since?;
                        Some(self.state.slow_down_totals(&pin_key, since))
                    });
                let Decided {
                    result,
                    mut writes,
                    mut record,
                    summary,
                    shed_round,
                    landing,
                } = decide(&mut self.state, &snapshot, &request, &mut rand::rng());
                // A round that marked the request's own pin wrote that row ahead of the write that replaced it, so a
                // release in the same selection reads the mark off the round's write: the row as it stood before the
                // selection carries none.
                let marked_here = writes.iter().rev().find_map(|write| match write {
                    StateWrite::UpsertPin(row)
                        if row.key_parts() == pin_key.parts()
                            && mark_holds(row)
                            && before.as_ref().is_some_and(|old| old.epoch == row.epoch) =>
                    {
                        Some(row.clone())
                    }
                    _ => None,
                });
                // The cleared mark reaches the store with the selection's own write of the pin, else with this one of
                // the row as the selection left it. A pin the selection took off the state is not written back.
                if cleared
                    && !writes.iter().any(|write| {
                        matches!(write, StateWrite::UpsertPin(row) if row.key_parts() == pin_key.parts())
                    })
                {
                    if let Some(row) = self.state.pin(&pin_key) {
                        writes.push(StateWrite::UpsertPin(row.clone()));
                    }
                }
                self.write(writes);
                // The selection read the list off the pin the request found, and each pin event of that pin carries it.
                let released = record
                    .pin
                    .as_ref()
                    .map(|pin| pin.released.clone())
                    .unwrap_or_default();
                // Collected rather than emitted, so the decision naming them goes out first and the ledger lands
                // its row and its pin events in one tick.
                let mut pin_events = Vec::new();
                let pool_id = record.request.pool_id.as_str();
                let after = self.state.pin(&pin_key);
                let now = request.now;
                let selected = matches!(result, SelectResult::Selected(_));
                let mut left: Option<&'static str> = None;
                match (before.as_ref(), after) {
                    (None, Some(new)) if selected => match self.invalidated.remove(&pin_key) {
                        Some(entry) if entry.within(now, &snapshot) => {
                            let (reason, released) = (entry.reason(), entry.released());
                            pin_events.push(RouterEvent::pin_migrated(
                                &pin_key,
                                entry.row.account_id,
                                new,
                                reason,
                                released,
                                &record,
                                record.outcome.cause.clone(),
                                now,
                            ));
                        }
                        lapsed => {
                            // A deleted account's trace that lapsed before the purge's sweep met it ends at this
                            // request, with the expiry the sweep would write.
                            pin_events.extend(
                                lapsed.and_then(|entry| entry.expiry(&pin_key, &snapshot, now)),
                            );
                            pin_events.push(RouterEvent::pin_created(
                                &pin_key,
                                new,
                                Some(pool_id.to_string()),
                                now,
                            ));
                        }
                    },
                    (Some(old), Some(new)) if old.epoch != new.epoch => {
                        if let SelectResult::Selected(selection) = &result {
                            match selection.trace.moved {
                                // The trace's word: a rule's move, under the line's word where the spent rule moved
                                // the pin off an account at a line, whose event carries no list, or a live pin
                                // replaced onto another account, whose event keeps the whole list.
                                Some(word) => {
                                    let rule = selection.migrated.is_some();
                                    pin_events.push(RouterEvent::pin_migrated(
                                        &pin_key,
                                        old.account_id.clone(),
                                        new,
                                        word,
                                        if rule { Vec::new() } else { released.clone() },
                                        &record,
                                        None,
                                        now,
                                    ));
                                    if !rule {
                                        left = Some("moved");
                                    }
                                }
                                None => {
                                    // An expiry: the list holds `expired`, or the pin was replaced on its own
                                    // account. It names no source.
                                    left = Some("released");
                                    pin_events.push(RouterEvent::pin_expired(
                                        &pin_key,
                                        &old.account_id,
                                        released.clone(),
                                        Some(pool_id.to_string()),
                                        now,
                                    ));
                                    pin_events.push(RouterEvent::pin_created(
                                        &pin_key,
                                        new,
                                        Some(pool_id.to_string()),
                                        now,
                                    ));
                                }
                            }
                        }
                    }
                    (Some(old), None) => {
                        left = Some("released");
                        pin_events.push(RouterEvent::pin_expired(
                            &pin_key,
                            &old.account_id,
                            released,
                            Some(pool_id.to_string()),
                            now,
                        ));
                    }
                    _ => {}
                }
                // A failover's landing finds no row under the key, since the failover took it, and neither does a
                // lapsed agent's return, whose record stands in for the row that the purge, a release at a client
                // error or a failover past its minute took.
                let stood_on = before
                    .as_ref()
                    .or(request.failed_over.as_ref().map(|failed| &failed.row))
                    .map(Stood::Row)
                    .or(lapsed.as_ref().map(Stood::Lapsed));
                if selected {
                    self.observe_landing(&pin_key, stood_on, &request);
                }
                record.outcome.pin_events = pin_events.iter().filter_map(pin_event_facts).collect();
                // The mark the selection cleared (a heal, the move that consumed it, or the pool's switch turned off),
                // else the one the pin that left here carried, which left with it: `moved` where its placement on
                // another account moved it, `released` where it left without a move.
                let mark = before.as_ref().and_then(|old| {
                    let cleared = record.outcome.mark_cleared.as_ref();
                    let account_id = old.account_id.clone();
                    match cleared {
                        Some(facts) => Some(RouterEvent::mark_cleared(
                            account_id,
                            pin_key.clone(),
                            facts.clone(),
                            Some(pool_id.to_string()),
                            request.now,
                        )),
                        None => left.and_then(|reason| {
                            cleared_mark(old, reason, Some(pool_id.to_string()), request.now)
                                .or_else(|| {
                                    marked_here.as_ref().and_then(|row| {
                                        cleared_mark(
                                            row,
                                            reason,
                                            Some(pool_id.to_string()),
                                            request.now,
                                        )
                                    })
                                })
                        }),
                    }
                });
                // What the selection booked, read before the record leaves on the broadcast.
                let booked = record
                    .outcome
                    .reservation
                    .as_ref()
                    .map(|booked| (booked.account_id.clone(), booked.rewrite.clone()));
                let round = shed_round.map(|round| RouterEvent::SheddingRound {
                    account_id: round.account_id,
                    pool_id: record.request.pool_id.clone(),
                    request_id: request.request_id.clone(),
                    pin: round.pin,
                    round: Box::new(round.facts),
                    at: request.now,
                });
                self.emit(RouterEvent::Decision {
                    summary: Arc::new(summary),
                    record: Arc::new(record),
                    at: request.now,
                });
                for event in pin_events.into_iter().chain(mark).chain(round) {
                    self.emit(event);
                }
                if request.agent_id == MAIN_AGENT {
                    // The wait ends at this selection, whatever the selection does with the pin.
                    let mut kinds: Vec<PinActionKind> = reset_end
                        .map(|hold| reset_ended(hold, &request))
                        .into_iter()
                        .collect();
                    kinds.extend(self.pin_actions(
                        &snapshot, &pin_key, stood_on, &request, &result, landing, span_left,
                    ));
                    kinds.extend(self.reset_started(&pin_key, &request));
                    self.announce(&pin_key, request.now, kinds);
                }
                self.slow_down_edges(request.now);
                if let Some((account_id, rewrite)) = booked {
                    for (window, share) in rewrite {
                        let Some(after) = self.state.predicted(&account_id, &window, request.now)
                        else {
                            continue;
                        };
                        self.predicted_spent(
                            &account_id,
                            &window,
                            after.utilization - share,
                            &request.request_id,
                            request.now,
                        );
                    }
                }
                let (cancel, ticket, funding_ordinal) = match &result {
                    // Charged here, in the one place selections are serialized, so the count the next selection
                    // reads already holds this one: a ticket taken at the dial, awaits later, would let every
                    // selection answered in between read the same count and land over the cap. A token count
                    // takes none: it is bound to no cap.
                    SelectResult::Selected(selection) => {
                        let ticket = (!request.count).then(|| {
                            self.state
                                .in_flight()
                                .dispatched(&selection.account.id, request.now)
                        });
                        // The placed attempt's ticket is the funding retry's claim, so the one slot frees when that
                        // attempt ends, however long its head takes.
                        let funding_ordinal = match (&ticket, selection.account.state) {
                            (Some(ticket), AccountState::FundingRequired) => {
                                Some(self.state.claim_funding_retry(
                                    &selection.account.id,
                                    selection.account.incarnation,
                                    ticket.id(),
                                    request.now,
                                ))
                            }
                            _ => None,
                        };
                        (
                            self.token(&selection.account.id).child_token(),
                            ticket,
                            funding_ordinal,
                        )
                    }
                    SelectResult::Exhausted(_)
                    | SelectResult::Held(_)
                    | SelectResult::Refused(_) => (CancellationToken::new(), None, None),
                };
                let _ = reply.send(SelectAnswer {
                    result,
                    cancel,
                    ticket,
                    funding_ordinal,
                });
            }
            Command::Report(report, seq) => self.numbered_report(report, seq),
            Command::RecordRefusal { request, refusal } => self.record_refusal(&request, &refusal),
            // The top of this turn drained the map already.
            Command::Coalesced => {}
            Command::FundingWritten { rows } => {
                for row in rows {
                    self.state.funding_written(
                        &row.account_id,
                        row.incarnation,
                        row.ordinal,
                        row.revision,
                    );
                }
            }
            Command::StateMoved { rows } => self.state_moved(rows),
            #[cfg(any(test, feature = "debug-hooks"))]
            Command::Park { release, reply } => {
                let _ = reply.send(());
                // Awaited inside the loop, so no command is taken until the guard drops.
                let _ = release.await;
            }
            #[cfg(any(test, feature = "debug-hooks"))]
            Command::StampProjectionOver {
                pool_id,
                account_id,
                at,
                reset,
                reply,
            } => {
                // Cleared first, since a note over a held stamp can keep that stamp's instant.
                self.state
                    .note_projection(&pool_id, &account_id, false, None, at);
                self.state
                    .note_projection(&pool_id, &account_id, true, reset, at);
                let _ = reply.send(());
            }
            Command::Resolve {
                spelling,
                dated_id,
                at,
                reply,
            } => {
                self.resolve(&spelling, &dated_id, at);
                let _ = reply.send(());
            }
            // The purge tick held since the start is still due, so the loop's next turn runs the first purge.
            Command::ReleasePurge => self.purge_held = false,
            Command::Canonicals { models, reply } => {
                let _ = reply.send(
                    models
                        .iter()
                        .map(|model| self.state.canonical(model).to_string())
                        .collect(),
                );
            }
            Command::Reload { reply } => {
                self.reload_waiters.push(reply);
                if self.load_waiters.is_none() {
                    self.start_load();
                }
            }
            Command::Swap { loaded, started_at } => {
                let answer = loaded.map(|(load, guardrails, digest_key)| {
                    self.swap(load, guardrails, digest_key, started_at)
                });
                for waiter in self.load_waiters.take().into_iter().flatten() {
                    let _ = waiter.send(answer.clone());
                }
                if !self.reload_waiters.is_empty() {
                    self.start_load();
                }
            }
            Command::Shutdown { .. } => unreachable!("the loop takes shutdown before handle"),
            Command::ClearCooldown {
                account_id,
                scope,
                reply,
            } => {
                let cleared = self.release_cooldown(account_id, scope, "admin");
                let _ = reply.send(cleared);
            }
            Command::Pins { reply } => {
                let _ = reply.send(self.state.pins());
            }
            Command::PinsOf { keys, reply } => {
                let _ = reply.send(
                    keys.iter()
                        .filter_map(|key| self.state.pin(key))
                        .map(|row| {
                            (
                                row.key(),
                                Holder {
                                    account_id: row.account_id.clone(),
                                    incarnation: row.incarnation,
                                },
                            )
                        })
                        .collect(),
                );
            }
            Command::PinsStanding { reply } => {
                let snapshot = self.snapshot();
                let fallback_ms = saturating_ms(self.config.cooldown_fallback);
                let _ = reply.send(pins_standing(
                    &self.state,
                    &snapshot,
                    self.state.pins(),
                    (self.clock)(),
                    fallback_ms,
                ));
            }
            Command::SessionPinsStanding {
                key_id,
                key_generation,
                session_id,
                reply,
            } => {
                let snapshot = self.snapshot();
                let fallback_ms = saturating_ms(self.config.cooldown_fallback);
                let pins = self
                    .state
                    .pin_rows()
                    .filter(|pin| {
                        pin.key_id == key_id
                            && pin.key_generation == key_generation
                            && pin.session_id == session_id
                    })
                    .cloned();
                let _ = reply.send(pins_standing(
                    &self.state,
                    &snapshot,
                    pins,
                    (self.clock)(),
                    fallback_ms,
                ));
            }
            Command::SessionStanding {
                key_id,
                key_generation,
                session_id,
                reply,
            } => {
                let snapshot = self.snapshot();
                let fallback_ms = saturating_ms(self.config.cooldown_fallback);
                let _ = reply.send(session_standing(
                    &self.state,
                    &snapshot,
                    &key_id,
                    key_generation,
                    &session_id,
                    (self.clock)(),
                    fallback_ms,
                ));
            }
            Command::PoolPinsStanding { pool_id, reply } => {
                let snapshot = self.snapshot();
                let fallback_ms = saturating_ms(self.config.cooldown_fallback);
                let mut pins: Vec<PinRow> = match snapshot.pool(&pool_id) {
                    Some(pool) => self
                        .state
                        .pin_rows()
                        .filter(|pin| keyed_in(&snapshot, pool, pin))
                        .cloned()
                        .collect(),
                    None => Vec::new(),
                };
                pins.sort_by(|a, b| a.key_parts().cmp(&b.key_parts()));
                let _ = reply.send(pins_standing(
                    &self.state,
                    &snapshot,
                    pins,
                    (self.clock)(),
                    fallback_ms,
                ));
            }
            Command::Projections { pool_id, reply } => {
                let snapshot = self.snapshot();
                let fallback_ms = saturating_ms(self.config.cooldown_fallback);
                let _ = reply.send(projections(
                    &self.state,
                    &snapshot,
                    &pool_id,
                    (self.clock)(),
                    fallback_ms,
                ));
            }
            Command::PinsByPool { reply } => {
                let snapshot = self.snapshot();
                let mut by_pool: BTreeMap<&str, u64> = BTreeMap::new();
                for key_id in self.state.pin_key_ids() {
                    let pool = snapshot
                        .key(key_id)
                        .map_or(UNATTRIBUTED_POOL, |k| k.pool_id.as_str());
                    *by_pool.entry(pool).or_default() += 1;
                }
                let counts = by_pool
                    .into_iter()
                    .map(|(pool, count)| (pool.to_string(), count))
                    .collect();
                let _ = reply.send(counts);
            }
            Command::ProbeHolds { reply } => {
                let now = (self.clock)();
                let snapshot = self.snapshot();
                let fallback_ms = saturating_ms(self.config.cooldown_fallback);
                let mut holds = ProbeHolds::default();
                for member in snapshot.budgeted_members() {
                    let spends: Vec<&MemberSpend> = self
                        .state
                        .member_spends_of(&member.pool_id, &member.account_id)
                        .collect();
                    if budget_reached(member, &spends, now).is_some() {
                        holds
                            .budgets
                            .insert((member.pool_id.clone(), member.account_id.clone()));
                    }
                }
                holds.overage = self
                    .state
                    .overages()
                    .into_iter()
                    .filter(|(_, evidence)| evidence.stands(now, fallback_ms))
                    .map(|(account_id, _)| account_id)
                    .collect();
                // Each weekly window on its own reading, in `closed_at`'s order: `closed_at` names the one closing window
                // that resets last, and the gate reads each window that a model draws with its own reset, an undated
                // one included.
                for pool in snapshot.pools() {
                    for member in snapshot.members(&pool.id) {
                        let account_id = &member.account_id;
                        for window in all_plan_windows().filter(|window| is_weekly_window(window)) {
                            let Some(line) = line_on(
                                &self.state,
                                &snapshot,
                                pool,
                                account_id,
                                window,
                                window,
                                now,
                            ) else {
                                continue;
                            };
                            holds.line_windows.push(LineWindow {
                                pool_id: pool.id.clone(),
                                account_id: account_id.clone(),
                                window: window.to_string(),
                                reset: self
                                    .state
                                    .predicted(account_id, window, now)
                                    .and_then(|reading| reading.reset),
                                line,
                                refuses: line.refuses_on(pool),
                            });
                        }
                    }
                }
                // Shared across the ask as the standings ask shares them: the list reads standard pins alone, so a
                // pin's eligible set depends on its pool and model, and a sibling's projections on its pool.
                let mut eligible_sets: HashMap<(String, String), Vec<Candidate>> = HashMap::new();
                let projections = ProjectionMemo::default();
                let affinity_handle = self.state.affinity();
                let affinity = affinity_handle.read().expect("affinity lock poisoned");
                for account in snapshot.accounts() {
                    let credits_blocked = self
                        .state
                        .credits_blocked(&snapshot, &account.id, now)
                        .is_some();
                    if credits_blocked {
                        holds.credits.insert(account.id.clone());
                    }
                    if spend_spent(&self.state, &snapshot, &account.id, now).is_some() {
                        holds.spent.insert(account.id.clone());
                    }
                    // As the spent rule reads them: it reads no plan window of a usage-based seat, which can keep a
                    // reading from before its class while the rule serves its turns.
                    let spent_windows = spent_plan_windows(
                        &self.state,
                        &snapshot,
                        &account.id,
                        all_plan_windows(),
                        now,
                    );
                    // The gate holds a probe on an account whose extra usage reads as blocked whatever the list says.
                    let off_spent = !credits_blocked && !spent_windows.is_empty();
                    let off_line = holds
                        .line_windows
                        .iter()
                        .any(|line| line.account_id == account.id);
                    if off_spent || off_line {
                        // A session of the hold class keeps its account under both rules, and a steering line serves
                        // it there.
                        let keep = |pin: &PinRow| !lane_is_fast(&pin.lane) && !pin.held();
                        // The ask writes no state, so the pins of one pool and one judged window share one read of
                        // the lines.
                        let mut closes: HashMap<(&str, &str), bool> = HashMap::new();
                        for pin in self.state.pins_on(&account.id, &keep) {
                            let Some(pool) = snapshot
                                .key_pool(&pin.key_id)
                                .filter(|pool| pool.shedding.migrate_when_spent)
                            else {
                                continue;
                            };
                            // At a spent window a session that holds account state keeps its account, where its turn
                            // reads the cache.
                            let spent = off_spent
                                && pool.overage_policy == OveragePolicy::Allow
                                && !pin.account_bound()
                                && plan_windows(&pin.model).any(|name| {
                                    spent_windows.iter().any(|(_, window)| *window == name)
                                });
                            // No overage policy lifts a line, and an account at a line reads no spent window, so the
                            // gate holds at a steering line through this list alone. A session bound by web search or
                            // advisor results alone goes on to the spent rule at a line.
                            let judged = window_for(&pin.model);
                            let closed = off_line
                                && *closes.entry((pool.id.as_str(), judged)).or_insert_with(|| {
                                    closed_at(
                                        &self.state,
                                        &snapshot,
                                        pool,
                                        &account.id,
                                        judged,
                                        now,
                                    )
                                    .is_some()
                                });
                            if !(spent || closed) {
                                continue;
                            }
                            let eligible = eligible_sets
                                .entry((pool.id.clone(), pin.model.clone()))
                                .or_insert_with(|| {
                                    standing_eligible(
                                        &self.state,
                                        &snapshot,
                                        pool,
                                        &pin.model,
                                        false,
                                        now,
                                        fallback_ms,
                                    )
                                });
                            if standing_spent_move(
                                &self.state,
                                &snapshot,
                                &affinity,
                                pool,
                                eligible,
                                pin,
                                now,
                                fallback_ms,
                                &projections,
                            ) {
                                holds.spent_moves.insert(pin.key());
                            }
                        }
                    }
                    for (reset, window) in spent_windows {
                        holds
                            .spent_windows
                            .push((account.id.clone(), window.to_string(), reset));
                    }
                }
                let _ = reply.send(holds);
            }
            Command::ProfileAnswered {
                account_id,
                incarnation,
                left_at,
                reply,
            } => {
                // Answered once set, so a sample that the quota poll sends behind the call's return reads the flag.
                if self.snapshot().holder(&account_id, incarnation).is_some() {
                    for ((account, _), pending) in &mut self.pending_drops {
                        // A read that left before the fall's first reading holds the pair from before the change, so
                        // it answers no fall.
                        if *account == account_id && left_at >= pending.first_seen_at {
                            pending.answered = true;
                        }
                    }
                }
                let _ = reply.send(());
            }
            Command::Cooldowns { reply } => {
                let _ = reply.send(self.state.cooldowns());
            }
            Command::FundingRetries { reply } => {
                let _ = reply.send(self.state.funding_retries());
            }
            Command::MemberSpends { reply } => {
                let snapshot = self.snapshot();
                let rows = snapshot
                    .budgeted_members()
                    .flat_map(|m| {
                        self.state
                            .member_spends_live(&snapshot, &m.pool_id, &m.account_id)
                            .into_iter()
                            .cloned()
                    })
                    .collect();
                let _ = reply.send(rows);
            }
            Command::Overages { reply } => {
                let _ = reply.send(self.state.overages());
            }
            Command::Samples { reply } => {
                let now = (self.clock)();
                let samples = self
                    .state
                    .samples()
                    .into_iter()
                    .map(|(id, read)| {
                        let predicted = self.state.predict_sample(&id, read, now);
                        (id, predicted)
                    })
                    .collect();
                let _ = reply.send(samples);
            }
            Command::ReportedSamples { reply } => {
                let _ = reply.send(self.state.samples());
            }
            Command::SpendWindows { reply } => {
                let now = (self.clock)();
                let snapshot = self.snapshot();
                let mut windows: Vec<(String, SpendWindow)> = snapshot
                    .accounts()
                    .filter_map(|account| {
                        self.state
                            .spend_window(&snapshot, &account.id, now)
                            .map(|window| (account.id.clone(), window))
                    })
                    .collect();
                windows.sort_by(|a, b| a.0.cmp(&b.0));
                let _ = reply.send(windows);
            }
            Command::Touch {
                key_id,
                presented,
                rotated_at,
            } => {
                let now = (self.clock)();
                // Debounced per presentation, so a retired-secret touch is never swallowed by a live one that
                // landed inside the same minute: the retired stamp is what the console's count leans on. A
                // stamp from before a key rotated again never debounces the newly retired secret's first
                // touch, or that secret's use would stay unstamped until the earlier grace expired on its own.
                let slot = (key_id.clone(), presented);
                let due = match self.touched_at.get(&slot) {
                    Some((_, stamped_rotation)) if *stamped_rotation != rotated_at => true,
                    Some((at, _)) => now - at >= saturating_ms(self.config.touch_interval),
                    None => true,
                };
                if due {
                    self.touched_at.insert(slot, (now, rotated_at));
                    let store = self.store.clone();
                    tokio::task::spawn_blocking(move || {
                        let _ = store.touch_api_key(
                            &key_id,
                            now,
                            presented == Presented::Retired,
                            rotated_at,
                        );
                    });
                }
            }
        }
    }

    /// Applies the report, then for an affinity report publishes its number: a report `moved_past` passes over
    /// is drained the same, so a waiter on it never waits out its bound.
    fn numbered_report(&mut self, report: Report, seq: Option<u64>) {
        self.report(report);
        if let Some(seq) = seq {
            self.reports.publish(seq);
        }
    }

    /// Applies every replacing reading the producers left in the pending map, in key order. A reading inserted
    /// before a control fact is queued always drains ahead of it, so a head's own sample still precedes its
    /// cooldown; one taken after a cooldown may drain before that cooldown's command, and then it lifts nothing
    /// and the next reading does.
    fn drain_pending(&mut self) {
        let readings = std::mem::take(&mut self.pending.lock().expect(PENDING_POISONED).readings);
        for report in readings.into_values() {
            self.report(report);
        }
    }

    /// The loop's last drain: what it takes lands, and a reading after it counts as dropped.
    fn final_drain(&mut self) {
        for report in take_final(&self.pending).into_values() {
            self.report(report);
        }
    }

    fn report(&mut self, report: Report) {
        match report {
            Report::Affinity(report) => {
                // The account's next holder passes the report over, so it writes no row and its decision's cache map
                // reads empty, as an answer's that wrote none does.
                if self.moved_past(&report.account_id, report.incarnation) {
                    self.emit(cache_map_written(&report, &[]));
                    return;
                }
                let rows = self
                    .state
                    .affinity()
                    .write()
                    .expect("affinity lock poisoned")
                    .record(&report);
                self.emit(cache_map_written(&report, &rows));
                if !rows.is_empty() {
                    self.write(vec![StateWrite::UpsertAffinity(rows)]);
                }
            }
            Report::AgentEnded {
                key_id,
                session_id,
                agent_id,
            } => {
                // The companion names no model, so every pin the agent holds under the key and session ends with it.
                let marked = self.state.mark_agent_ended(&key_id, &session_id, &agent_id);
                self.write(marked.into_iter().map(StateWrite::UpsertPin).collect());
            }
            Report::KeepaliveStop {
                key_id,
                session_id,
                agent_id,
                stopped,
            } => {
                let marked =
                    self.state
                        .mark_keepalive_stopped(&key_id, &session_id, &agent_id, stopped);
                self.write(marked.into_iter().map(StateWrite::UpsertPin).collect());
            }
            Report::MemberSpend(rows) => {
                let snapshot = self.snapshot();
                self.state.record_member_spend(&snapshot, rows);
            }
            Report::Accounting { degraded } => self.state.set_accounting_degraded(degraded),
            Report::Cooldown {
                account_id,
                mut row,
                refused_share,
                pin,
                generations,
            } => {
                if self.superseded(&account_id, generations) {
                    return;
                }
                // The router's own clock dates the row, so a sample is compared against the loop's timeline
                // rather than the relay's. The scope is canonicalized here too, not only inside
                // `record_cooldown`, so the write this pushes and the event it emits carry the same key the
                // state now holds the row under, whichever spelling the report named.
                row.set_at = (self.clock)();
                row.incarnation = generations.incarnation;
                row.scope = self.state.canonical_scope(&row.scope);
                // A fast-lane row moves the session for fast mode alone. The name tells the drawer it was no
                // rate limit on the account's standard traffic.
                let fast_lane = match row.scope {
                    CooldownScope::Fast | CooldownScope::FastCredits => true,
                    CooldownScope::Account | CooldownScope::Model(_) => false,
                };
                let moved = if fast_lane { "fast_lane" } else { "cooldown" };
                // A seat's account row and its model rows keep the line that a later spend reading must come under to
                // lift them. A refusal at the cap keeps the share that its own response named, 1.0 where it named
                // none, since the seat stood at its cap, so a poll that landed between the refusal and this instant
                // does not lower it. A `Retry-After` alone names no cap, so the row keeps the share the state reads
                // and lifts on a raised cap or a reset inside the wait. A plan window's row keeps the state's share
                // too, and any reading with room lifts it.
                row.spend_share = if fast_lane {
                    None
                } else {
                    self.state
                        .spend_window(&self.snapshot(), &account_id, row.set_at)
                        .map(|window| {
                            if row.window == RETRY_AFTER_WINDOW || is_plan_window(&row.window) {
                                window.utilization.unwrap_or(1.0)
                            } else {
                                refused_share.unwrap_or(1.0)
                            }
                        })
                };
                let mut writes = Vec::new();
                let (changed, held) = self.state.record_cooldown(row.clone());
                // The event, the move's cause and the write name the row the state holds behind the merge: a repeat
                // under a shorter deadline keeps the standing deadline, reason and window. The writer's backlog keeps
                // one write per row and the store writes the row it is handed whole, so the incoming row would replace
                // the merged one.
                let held = held.clone();
                let cause = MoveCause::Cooldown {
                    scope: row.scope.to_string(),
                    reason: held.reason.clone(),
                    window: Some(held.window.clone()),
                };
                if changed {
                    self.emit(RouterEvent::CooldownSet {
                        account_id: account_id.clone(),
                        scope: row.scope.clone(),
                        until: held.until,
                        reason: held.reason.clone(),
                        window: held.window.clone(),
                        source_request_id: row.source_request_id.clone(),
                        at: (self.clock)(),
                    });
                    writes.push(StateWrite::UpsertCooldown(held));
                }
                if let Some(mut pin) = pin {
                    let key = self.canonical_pin(&mut pin);
                    // A fast-lane row refuses the fast lane alone: once a later turn moved the pin to another
                    // lane, the session no longer asks for what the row refuses, so a late refusal leaves it.
                    let left_lane = fast_lane
                        && self.state.pin(&key).is_some_and(|current| {
                            current.lane != self.state.canonical_lane(&pin.lane)
                        });
                    if left_lane {
                        tracing::debug!(
                            key_id = %key.key_id,
                            session_id = %key.session_id,
                            agent_id = %key.agent_id,
                            model = %key.model,
                            report_lane = %pin.lane,
                            pin_lane = %self.state.pin(&key).map_or("", |p| p.lane.as_str()),
                            "a fast refusal from a lane the pin has left leaves the pin"
                        );
                    } else {
                        writes.extend(self.invalidate_failover(
                            &pin,
                            key,
                            &account_id,
                            moved,
                            Some(cause),
                        ));
                    }
                }
                self.write(writes);
            }
            Report::Credits {
                account_id,
                mut state,
                incarnation,
            } => {
                let snapshot = self.snapshot();
                if holder(&snapshot, &account_id, incarnation).is_none() {
                    return;
                }
                state.incarnation = incarnation;
                let observed_at = state.observed_at;
                let room = state.blocked().is_none();
                let usage_based = snapshot.usage_based(&account_id);
                let seat_share = state.utilization.filter(|_| usage_based);
                let row = RoutingState::credits_row(&account_id, &state);
                // Read before the fold replaces it, and the holder's own: another holder's state is no edge. The edge's
                // before is the state the selector read at this clock, a lapsed spend share included.
                let before = self.state.credits_of(&account_id, incarnation).cloned();
                let blocked_before = self
                    .state
                    .credits_blocked(&snapshot, &account_id, (self.clock)())
                    .map(String::from);
                let after = state.clone();
                if !self.state.record_credits(&account_id, state) {
                    return;
                }
                if usage_based {
                    self.state.record_poll_share(&account_id, observed_at);
                }
                self.write(vec![StateWrite::UpsertCredits(row)]);
                let blocked_after = after.blocked().map(String::from);
                if blocked_before != blocked_after {
                    self.emit(RouterEvent::FastCreditsChanged {
                        account_id: account_id.clone(),
                        before,
                        after,
                        blocked_before,
                        blocked_after,
                        at: (self.clock)(),
                    });
                }
                if !room {
                    return;
                }
                // Credits with room lift a refusal only when read after it: an earlier reading says nothing about
                // the state that refused the request. Extra usage funds a request past a spent plan window, so the
                // reading lifts the credits row and the spent-window rows: an account rate limit naming a plan
                // window, and a model's rate limit, which on an OAuth account (the only kind the poll reads) is its
                // week's. The fast lane's rate limit and a model rejection stay, since the reading measures neither.
                // A spend does not fall inside its window, so on a usage-based seat a share under the one held at the
                // refusal is the first reading that shows room again. A seat's model row takes its account row's two
                // rules: with room where it names a plan window, else only under its kept share.
                let now = (self.clock)();
                let under_kept_share = |row: &CooldownRow| {
                    seat_share.is_some_and(|share| share < row.spend_share.unwrap_or(1.0))
                };
                let mut lifted: Vec<CooldownScope> = self
                    .state
                    .cooldowns_of(&account_id, now)
                    .filter(|row| observed_at > row.set_at)
                    .filter(|row| match row.scope {
                        CooldownScope::FastCredits => true,
                        CooldownScope::Model(_) => {
                            row.reason == RATE_LIMIT_REASON
                                && (!usage_based
                                    || is_plan_window(&row.window)
                                    || under_kept_share(row))
                        }
                        CooldownScope::Account => {
                            (row.reason == RATE_LIMIT_REASON && is_plan_window(&row.window))
                                || under_kept_share(row)
                        }
                        CooldownScope::Fast => false,
                    })
                    .map(|row| row.scope.clone())
                    .collect();
                lifted.sort();
                for scope in lifted {
                    self.release_cooldown(account_id.clone(), scope, "recovered");
                }
            }
            Report::Overage {
                account_id,
                mut evidence,
                incarnation,
            } => {
                let snapshot = self.snapshot();
                if holder(&snapshot, &account_id, incarnation).is_none() {
                    return;
                }
                // A usage-based seat's overage family is its spend window, which `Report::SpendHead` carries. A leg
                // that read its snapshot before the class landed still reports it here, and it records nothing.
                if snapshot.usage_based(&account_id) {
                    return;
                }
                evidence.incarnation = incarnation;
                let at = evidence.observed_at;
                let (was, since) = match self.state.overage(&account_id) {
                    Some(current) => (current.in_use, current.since),
                    None => (false, None),
                };
                if self.state.record_overage(&account_id, evidence) {
                    // The flag as it now stands on the record just folded, not the predicate: this detects the
                    // report's own edge, which a reset passing quietly between reports must not retrigger.
                    let now_in_use = self.state.overage(&account_id).is_some_and(|e| e.in_use);
                    match (was, now_in_use) {
                        (false, true) => self.emit(RouterEvent::OverageStarted {
                            account_id: account_id.clone(),
                            at,
                        }),
                        (true, false) => self.emit(RouterEvent::OverageEnded {
                            account_id: account_id.clone(),
                            since,
                            at,
                        }),
                        _ => {}
                    }
                    // The row is built from the normalized state, not the incoming evidence: `since` is what the
                    // state kept across consecutive in-use heads.
                    if let Some(current) = self.state.overage(&account_id) {
                        self.write(vec![StateWrite::UpsertOverage(phoebis_store::OverageRow {
                            account_id: account_id.clone(),
                            in_use: current.in_use,
                            since: current.since,
                            reset: current.reset,
                            observed_at: current.observed_at,
                            source: current.source,
                            incarnation: current.incarnation,
                        })]);
                    }
                }
            }
            Report::SpendHead {
                account_id,
                utilization,
                reset,
                observed_at,
                incarnation,
            } => {
                if self.moved_past(&account_id, incarnation) {
                    return;
                }
                // A head on a usage-based seat is no overage episode, so the fold emits no event. The share persists as
                // the poll's does, and the reset stays in memory.
                let held = self.state.spend_head(&account_id);
                let moved = self.state.record_spend_head(
                    &account_id,
                    utilization,
                    reset,
                    observed_at,
                    incarnation,
                );
                // Once per instant: every head of the month repeats the reset, and only a new one is news.
                if let Some((head_reset, at)) = self
                    .state
                    .spend_head(&account_id)
                    .filter(|(head_reset, _)| held.is_none_or(|(before, _)| before != *head_reset))
                {
                    let estimate = spend_reset_estimate(at);
                    if head_reset != estimate {
                        tracing::info!(
                            account = %account_id,
                            head_reset,
                            estimate,
                            "a head named a spend reset apart from the estimate"
                        );
                    }
                }
                if !moved {
                    return;
                }
                if let Some(state) = self.state.credits_of(&account_id, incarnation) {
                    let row = RoutingState::credits_row(&account_id, state);
                    self.write(vec![StateWrite::UpsertCredits(row)]);
                }
            }
            Report::PinInvalidated {
                account_id,
                mut pin,
                mark,
                generations,
            } => {
                if self.superseded(&account_id, generations) {
                    return;
                }
                let key = self.canonical_pin(&mut pin);
                let cause = mark.map(|(state, cause)| MoveCause::Mark {
                    state: state.as_str(),
                    cause: cause.as_str(),
                });
                // The reason stays `mark` for a failover the relay sent unmarked too, which names no cause.
                let writes = self.invalidate_failover(&pin, key, &account_id, "mark", cause);
                self.write(writes);
            }
            Report::PinReleased {
                mut pin,
                generations,
            } => {
                let key = self.canonical_pin(&mut pin);
                // The request that created the pin has ended, so a mark its landing set waits for nothing: the
                // backstop for a `Head` the closed mailbox refused.
                if self
                    .state
                    .pin(&key)
                    .is_some_and(|current| current.epoch == pin.epoch)
                {
                    self.state.clear_head_mark_of(&key);
                }
                // The epoch names the one pin the request created, and with it the account the generations are
                // checked against; a pin replaced since is another placement's to keep. A pin some selection
                // renewed after its placement is serving another turn of the session, so the error that ended
                // the first turn no longer speaks for it.
                if self.state.renewed_since_placement(&key) {
                    return;
                }
                let Some(current) = self
                    .state
                    .pin(&key)
                    .filter(|current| current.epoch == pin.epoch)
                    .cloned()
                else {
                    return;
                };
                if self.superseded(&current.account_id, generations) {
                    return;
                }
                // Nothing enters `invalidated`, since the pin never served. The refusal says nothing about the
                // session's figures or about where its account state lives, so the row leaves a record as an idle
                // expiry does.
                self.state.remove_pin(&key);
                let now = (self.clock)();
                let snapshot = self.snapshot();
                let pool_id = snapshot.key_pool(&key.key_id).map(|pool| pool.id.clone());
                self.emit(RouterEvent::pin_expired(
                    &key,
                    &current.account_id,
                    vec!["client_error"],
                    pool_id.clone(),
                    now,
                ));
                if let Some(event) = cleared_mark(&current, "released", pool_id, now) {
                    self.emit(event);
                }
                let writes = self.lapse_pin(&snapshot, key, &current, now);
                self.write(writes);
            }
            Report::PinRenewed {
                mut pin,
                now,
                usage,
                keepalive,
                cache_ttl_ms,
                fast,
                turn_end,
                thinking_tokens,
                input_transformations,
            } => {
                let key = self.canonical_pin(&mut pin);
                if let Some(current) = self.state.pin(&key) {
                    let same_epoch = current.epoch == pin.epoch;
                    // A probe's renewal is the refresh of the cache it read, which is another cache once the session
                    // changed lanes while it was in flight. A client's renewal folds its own burn whatever lane
                    // the pin moved to since, so it is not held to the lane.
                    let left_lane =
                        keepalive && current.lane != self.state.canonical_lane(&pin.lane);
                    if left_lane {
                        tracing::debug!(
                            key_id = %key.key_id,
                            session_id = %key.session_id,
                            agent_id = %key.agent_id,
                            model = %key.model,
                            report_lane = %pin.lane,
                            pin_lane = %current.lane,
                            "a probe renewal from a lane the pin has left leaves the pin"
                        );
                    }
                    // A request of the standing row reached its stream's end: a mark is set at a placement and a
                    // placement takes a new epoch, so a renewal of the same epoch belongs to the marked row, and
                    // clearing early only shortens a hold. The backstop for a `Head` the closed mailbox refused.
                    if same_epoch {
                        self.state.clear_head_mark_of(&key);
                    }
                    // The agent's end does not hang on the placement that served its last turn, so a pin moved
                    // since is marked as well.
                    let marked = turn_end == RenewalEnd::AgentEnded && self.state.mark_ended(&key);
                    let renews = same_epoch && !left_lane;
                    // Read and raised ahead of `pin_mut`, whose borrow the arm holds from there on. A probe's renewal
                    // writes the refresh stamp below, so it raises the count as a stamping selection does.
                    let stamp = self.state.stamp_of(&key);
                    if renews && keepalive {
                        self.state.raise_stamp(&key);
                    }
                    let renewed = renews.then(|| self.state.pin_mut(&key)).flatten();
                    if let Some(renewed) = renewed {
                        renewed.last_used_at = now;
                        // The lifetime belongs to the stamp that `warm_until` reads, so the row takes it from the
                        // request that set that stamp: a turn that refreshed the pin, a probe, and each request of a
                        // pin that only auxiliary requests have used. Each selection that stamps a pin, and each
                        // probe's renewal, raises the pin's count, a selection hands its count out, and the arm stores
                        // the lifetime where the report's count is the pin's.
                        if keepalive || pin.stamp == Some(stamp) || renewed.auxiliary_only {
                            renewed.cache_ttl_ms = cache_ttl_ms;
                        }
                        // A turn's stream end with its usage is the turn's end a classifier call that follows judges:
                        // `latest_turn_pin` reads it ahead of the pins' stamps. An auxiliary call on the agent's turn
                        // pin (the subagent summary fork among them), a compaction and an answer without usage end no
                        // turn.
                        let turn_ended =
                            matches!(turn_end, RenewalEnd::Turn | RenewalEnd::AgentEnded)
                                && usage.is_some();
                        if keepalive {
                            // A probe's selection judged nothing, since it replays another request's facts; the
                            // renewal is the refresh it wrote. Its usage is the keepalive's cost, never the
                            // session's burn.
                            renewed.last_refresh_at = now;
                        } else {
                            // A probe replays another request's headers and body, so the row keeps its entrypoint
                            // and its effort as it keeps its lane.
                            renewed.entrypoint.clone_from(&pin.entrypoint);
                            renewed.effort.clone_from(&pin.effort);
                            renewed.compacted |= turn_end == RenewalEnd::Compacted;
                            if let Some(usage) = usage {
                                // Every copy folds whatever the account's kind and nothing is priced here: the
                                // reader prices the copies its funding selects on the account the pin sits on when
                                // it reads, so leaving overage or moving between tiers needs no reset.
                                let window_ms =
                                    burn_window_ms(&self::current(&self.snapshot), &pin.key_id);
                                // The meter charges a request inside the peak band more, by its own regime's
                                // factor, so the banded copy weighs it by the band of the row's regime at the
                                // renewal, the row's entrypoint as the renewal leaves it. Dollars cost the same at
                                // every hour.
                                let band = self.config.band.at(
                                    FIVE_HOUR,
                                    renewed.entrypoint.as_deref(),
                                    now,
                                );
                                // A fast answer is usage credits: its tokens land in the row's fast copy, priced
                                // later through the fast table (`BurnRates::fast`). A standard answer folds into the
                                // plain and banded copies, the banded one weighed by the band. Every copy an answer
                                // does not land in only decays, the classifier copy among them.
                                let (plain, fast_weight) =
                                    if fast { (0.0, 1.0) } else { (1.0, 0.0) };
                                fold_usage(
                                    renewed,
                                    &usage,
                                    [plain, plain * band, fast_weight, 0.0],
                                    now,
                                    window_ms,
                                );
                                // A marked row keeps its compaction call's prompt until the agent's next turn reads
                                // the mark. An auxiliary answer in between would move the size that the turn's body is
                                // compared with.
                                if !renewed.compacted
                                    || turn_end == RenewalEnd::Compacted
                                    || turn_ended
                                {
                                    renewed.last_input_tokens = usage.prompt_tokens();
                                }
                                if let Some(tokens) = thinking_tokens.filter(|tokens| *tokens > 0) {
                                    // A sum of the id's previous holder holds none of this holder's blocks, so
                                    // the holder's own entry starts again.
                                    match renewed.thinking_sums.get_mut(&renewed.account_id) {
                                        Some(sum) if sum.incarnation == renewed.incarnation => {
                                            sum.tokens += tokens;
                                        }
                                        _ => {
                                            renewed.thinking_sums.insert(
                                                renewed.account_id.clone(),
                                                ThinkingSum {
                                                    incarnation: renewed.incarnation,
                                                    tokens,
                                                },
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        let row = renewed.clone();
                        // A client's answer with usage settles the key's open observation. A probe's answer and one
                        // without usage leave it.
                        let learned = usage.filter(|_| !keepalive).and_then(|usage| {
                            let prompt = usage.prompt_tokens();
                            let observation = self.state.take_observation(&key)?;
                            let binding =
                                observation.binding(prompt, input_transformations.as_ref())?;
                            Some((
                                (observation.left, observation.left_incarnation),
                                (row.account_id.clone(), row.incarnation),
                                binding,
                            ))
                        });
                        self.state.mark_renewed(&key);
                        if turn_ended {
                            self.state
                                .note_turn_end(&key, &row.account_id, row.incarnation);
                        }
                        // The session route reads the last request of the main agent's display pin alone. The relay
                        // forwards a usage of output tokens alone with its prompt counts at 0, whose share would read 0
                        // over 0.
                        if let Some(usage) = usage.filter(|usage| {
                            turn_ended
                                && !keepalive
                                && key.agent_id == MAIN_AGENT
                                && usage.prompt_tokens() > 0
                        }) {
                            self.state.note_last_request(
                                &key,
                                LastRequest {
                                    at: now,
                                    cache_read_share: usage.cache_read as f64
                                        / usage.prompt_tokens() as f64,
                                },
                            );
                        }
                        self.write(vec![StateWrite::UpsertPin(row)]);
                        if let Some((
                            (left, left_incarnation),
                            (served, served_incarnation),
                            binding,
                        )) = learned
                        {
                            let fact = self.state.learn_binding(
                                &key.model,
                                (&left, left_incarnation),
                                (&served, served_incarnation),
                                binding,
                                now,
                            );
                            self.write(vec![StateWrite::ReplaceThinkingBinding(fact)]);
                        }
                    } else if marked {
                        // A renewal of another epoch or of a lane the pin left writes no row, so the marked row is
                        // written alone.
                        if let Some(row) = self.state.pin(&key) {
                            self.write(vec![StateWrite::UpsertPin(row.clone())]);
                        }
                    }
                }
            }
            Report::Sample {
                account_id,
                mut sample,
                incarnation,
                source_request_id,
            } => {
                let snapshot = self.snapshot();
                if holder(&snapshot, &account_id, incarnation).is_none() {
                    return;
                }
                // Neither the poll nor a head knows the account's plan, and the pair is the one the account holds as
                // the reading lands: a later profile read moves the readings after it and leaves this week's alone.
                let (plan, tier) = (snapshot.plan(&account_id), snapshot.tier(&account_id));
                for reading in sample.windows.values_mut() {
                    reading.plan = plan.map(String::from);
                    reading.tier = tier.map(String::from);
                }
                // The edges compare each plan window's stored reading with the one that replaces it, so the stored
                // ones are read before the fold.
                let stored: HashMap<String, WindowReading> = sample
                    .windows
                    .keys()
                    .filter(|window| is_plan_window(window))
                    .filter_map(|window| {
                        let reading = self.state.sample(&account_id)?.reading(window)?;
                        Some((window.clone(), reading))
                    })
                    .collect();
                let now = (self.clock)();
                // Read before the fold as the stored readings are, since a wall the prediction announced clears from
                // the figure the prediction read over them.
                let predicted: HashMap<String, f64> = stored
                    .keys()
                    .filter_map(|window| {
                        let reading = self.state.predicted(&account_id, window, now)?;
                        Some((window.clone(), reading.utilization))
                    })
                    .collect();
                // Read ahead of `held_at_the_wall`, which gives a reading with no reset the stored one's and moves a
                // poll's figure inside its rounded percent.
                let polled = sample.poll.then(|| sample.windows.clone());
                let sample = self.held_at_the_wall(&account_id, sample, &stored, now);
                // A cooled account sends no requests, so a window the upstream reset ahead of the deadline it
                // announced reaches the router here and nowhere else. Only a sample newer than the stored one
                // answers for the account now: a head and a poll can cross, and the older one's reading is one
                // the window has already moved past.
                let Recorded { moved, dropped } =
                    self.state.record_sample(&account_id, sample.clone(), now);
                let mut writes = Vec::new();
                if !moved.is_empty() {
                    for row in self.state.recovered_cooldowns(
                        &account_id,
                        snapshot.usage_based(&account_id),
                        &sample,
                        now,
                    ) {
                        self.release_cooldown(row.account_id, row.scope, "recovered");
                    }
                    // An api_key bucket refills within a minute, so only the plan windows are worth a restart.
                    let windows: Vec<String> =
                        moved.into_iter().filter(|w| is_plan_window(w)).collect();
                    let mut restarted = false;
                    for window in &windows {
                        let Some(reading) = sample.windows.get(window) else {
                            continue;
                        };
                        // The restart and the drop count the whole points a poll named, and a head's as it lands.
                        let counted = polled
                            .as_ref()
                            .map_or(reading, |polled| &polled[window.as_str()]);
                        restarted |= stored.get(window).is_some_and(|stored| {
                            Self::restarted_ahead_of_turn(
                                stored,
                                counted,
                                polled.is_some()
                                    && window.as_str() == FIVE_HOUR
                                    && counted.reset.is_none(),
                            )
                        });
                        self.window_edges(
                            &account_id,
                            window,
                            stored.get(window),
                            predicted.get(window).copied(),
                            reading,
                            source_request_id.as_deref(),
                            now,
                        );
                        restarted |= self.window_drop(
                            &account_id,
                            window,
                            stored.get(window),
                            counted,
                            sample.poll,
                            now,
                        );
                    }
                    // One signal per report, however many of its windows show the restart, and a send that no receiver
                    // takes is no error.
                    if restarted {
                        let _ = self.restarts.send(WindowRestart {
                            account_id: account_id.clone(),
                            incarnation,
                        });
                    }
                    let rows = self.state.window_rows(&account_id, &windows, incarnation);
                    writes.extend(rows.into_iter().map(StateWrite::UpsertWindow));
                }
                // The fold ends the account's slow-down spans with the 5-hour window. The selection and the purge
                // each emit the edges of their own pass, so the drop emits its own rather than leave them to the next.
                if dropped.iter().any(|window| window == FIVE_HOUR) {
                    self.slow_down_edges(now);
                }
                // A settling poll can move nothing, as one that drains after a newer head does, so the drop and the
                // set are written whatever moved.
                for window in dropped {
                    tracing::info!(
                        account = %account_id,
                        window,
                        "a clean poll dropped the window, so its reading and charges leave the account"
                    );
                    writes.push(StateWrite::DeleteWindow {
                        account_id: account_id.clone(),
                        window,
                        incarnation,
                    });
                }
                // The set carries the instant of the poll that settled it, so a poll older than the set writes none.
                let settled = sample.poll
                    && sample
                        .windows
                        .keys()
                        .any(|window| window == FIVE_HOUR || window == SEVEN_DAY)
                    && self
                        .state
                        .sample(&account_id)
                        .and_then(|stored| stored.polled_at)
                        == Some(sample.observed_at);
                if settled {
                    writes.extend(
                        self.state
                            .window_set_row(&account_id, incarnation)
                            .map(StateWrite::UpsertWindowSet),
                    );
                }
                self.write(writes);
            }
            Report::Ended {
                request_id,
                attempt,
                at,
                cause,
            } => {
                // The request ended, so no head of it is still to come.
                self.state.clear_head_mark(&request_id, None);
                // A request that holds no booking (a count, a probe, a fast request, a renewal, one the purge gave up
                // on, one from before a restart) ends with nothing to release and nothing to say.
                if let Some(reservation) = self.state.release_reservation(&request_id) {
                    self.emit(RouterEvent::ReservationExpired {
                        account_id: reservation.account_id,
                        request_id,
                        attempt,
                        cause,
                        shares: reservation.rewrite,
                        age_ms: at - reservation.booked_at,
                        at,
                    });
                }
            }
            // A leg's report clears the mark its own landing set and never one a later landing of the same request
            // set, since the full mailbox's fallback can deliver an earlier leg's report after the failover's landing.
            Report::Head {
                request_id,
                attempt,
                ..
            } => {
                self.state.clear_head_mark(&request_id, Some(attempt));
            }
            Report::Organization {
                account_id,
                incarnation,
                organization,
            } => {
                let snapshot = self.snapshot();
                let Some(account) = holder(&snapshot, &account_id, incarnation) else {
                    return;
                };
                // A relay that compared against an earlier snapshot can report the organization the router holds.
                if snapshot.organization(&account_id) == Some(organization.as_str()) {
                    return;
                }
                // An account with no stored identity keeps the value in memory alone, for the life of the process.
                let stored = account.identity.is_some();
                self.republish_learned(&account_id, incarnation, &organization);
                if stored {
                    self.write(vec![StateWrite::SetOrganization {
                        account_id,
                        incarnation,
                        organization,
                    }]);
                }
            }
            Report::Usage {
                account_id,
                at,
                canonical_model,
                incarnation,
                usage,
                fast,
                judged,
                request_id,
                attempt: _,
                entrypoint,
            } => {
                // The usage replaces the booking, on every path below: a request that holds none (a renewal, a
                // request from before a restart, one whose booking the purge expired) still charges its account.
                self.state.release_reservation(&request_id);
                let snapshot = self.snapshot();
                let Some(account) = holder(&snapshot, &account_id, incarnation) else {
                    return;
                };
                // The one write a classifier call makes to a pin: its tokens enter the classifier copy of the pin its
                // selection judged, where that pin still stands on the account the call ran on. The pin is the
                // selection's, since another agent's turn can end while the call is upstream. A call that ran
                // elsewhere folds nothing, and the ledger holds its dollars.
                if let Some(pin) = judged.as_ref().and_then(|judged| judged.pin.as_ref()) {
                    let window_ms = burn_window_ms(&snapshot, &pin.key_id);
                    if let Some(row) = self.state.fold_classifier_copy(
                        pin,
                        (&account_id, incarnation),
                        &canonical_model,
                        &usage,
                        at,
                        window_ms,
                    ) {
                        self.write(vec![StateWrite::UpsertPin(row)]);
                    }
                }
                // A fast completion draws usage credits, and the client's classifier call on its judged turn's
                // account takes no share of a plan window, so neither charges one.
                if fast
                    || judged
                        .as_ref()
                        .is_some_and(|judged| judged.charge == JudgedCharge::On)
                {
                    return;
                }
                // An api_key account bills its tokens and a usage-based seat its spend window, so neither has a plan
                // window to charge, whatever tier the seat's profile names, and an account whose tier the profile has
                // not named yet or whose plan the cost model does not price has no factor to price through.
                if account.kind != phoebis_store::AccountKind::Oauth
                    || snapshot.usage_based(&account_id)
                {
                    return;
                }
                let Some(tier) = snapshot.priced_tier(&account_id) else {
                    return;
                };
                // The report's own entrypoint, never a booking's: an ordinary renewal holds none.
                let price = |window: &str| {
                    self.config.share.price(
                        window,
                        entrypoint.as_deref(),
                        tier,
                        &canonical_model,
                        usage,
                        at,
                    )
                };
                // A model week the table does not measure is priced as the 7-day share once, until the cost table
                // measures it. The share pricer says which.
                if let Some(own) =
                    model_week(&canonical_model).filter(|own| !self.config.share.measured(own))
                {
                    tracing::debug!(window = own, "a model window is priced unmeasured");
                }
                // A 5-hour window the account's set lacks takes no charge, so `predicted_spent` announces no wall
                // on it.
                let shares: Vec<(&str, f64)> = plan_windows(&canonical_model)
                    .filter(|window| {
                        *window != FIVE_HOUR || self.state.has_window(&account_id, FIVE_HOUR)
                    })
                    .filter_map(|window| price(window).map(|share| (window, share)))
                    .collect();
                let before: Vec<(&str, f64)> = shares
                    .iter()
                    .filter_map(|(window, _)| {
                        let reading = self.state.predicted(&account_id, window, at)?;
                        Some((*window, reading.utilization))
                    })
                    .collect();
                self.state.charge(&account_id, at, &shares);
                for (window, before) in before {
                    self.predicted_spent(&account_id, window, before, &request_id, at);
                }
                // The model week's share enters its hour, the record Pace's reservation reads the peak hour from.
                if let Some((week, share)) = model_week(&canonical_model).and_then(|week| {
                    shares
                        .iter()
                        .find(|(window, share)| *window == week && *share > 0.0)
                        .copied()
                }) {
                    let row = self
                        .state
                        .add_week_hour(&account_id, incarnation, week, at, share);
                    self.write(vec![StateWrite::UpsertModelWeekHour(row)]);
                }
            }
            Report::AccountState {
                account_id,
                state,
                generations,
                cause,
                detail,
                dispatched_ordinal,
            } => {
                if state != AccountState::FundingRequired
                    && dispatched_ordinal.is_some_and(|ordinal| {
                        self.state.funding_marked_since(&account_id, ordinal)
                    })
                {
                    tracing::debug!(
                        account = %account_id,
                        "a funding retry's success went out under an older mark than the newest and clears nothing"
                    );
                    return;
                }
                // The store keeps no instant for a mark, so the retry is stamped here. A verdict about a holder the
                // id no longer has moves no retry, as its write moves no state.
                let mut marked_ordinal = None;
                if !self.superseded(&account_id, generations) {
                    if state == AccountState::FundingRequired {
                        let interval = saturating_ms(self.config.funding_retry);
                        marked_ordinal = Some(self.state.funding_marked(
                            &account_id,
                            generations.incarnation,
                            (self.clock)(),
                            interval,
                        ));
                    } else {
                        self.state.funding_cleared(&account_id);
                    }
                }
                // The relay decided; the store is the source the snapshot is rebuilt from, so the write comes
                // first and the reload follows once it has landed. The write is fenced by the incarnation and
                // both generations: a verdict about a credential that was replaced, a slot that was
                // disconnected, or a holder the id no longer has lands nowhere. It goes through the writer
                // every other routing write uses, so shutdown drains it rather than leaving a mark in a
                // detached task the runtime may drop unpolled.
                self.write(vec![StateWrite::AccountState {
                    account_id,
                    state,
                    generations,
                    cause,
                    detail,
                    marked_ordinal,
                }]);
            }
        }
    }

    fn resolve(&mut self, spelling: &str, dated_id: &str, at: i64) {
        let (rekey, merged_away) = self.state.rekey(spelling, dated_id, at);
        let snapshot = self.snapshot();
        for row in &merged_away {
            if let Some(event) = released_mark(&snapshot, row, at) {
                self.emit(event);
            }
        }
        // A late invalidation from a request admitted under the retiring spelling must still land beside the
        // moved pin rather than starting a fresh migration window under a key nothing selects on any more.
        let keys: Vec<PinKey> = self
            .invalidated
            .keys()
            .filter(|key| key.model == spelling)
            .cloned()
            .collect();
        for key in keys {
            if let Some(mut entry) = self.invalidated.remove(&key) {
                entry.row.model = dated_id.to_string();
                self.invalidated.insert(
                    PinKey {
                        model: dated_id.to_string(),
                        ..key
                    },
                    entry,
                );
            }
        }
        self.write(vec![StateWrite::Rekey(rekey)]);
    }

    /// Whether a report is about a slot or a credential the registry has moved past. A delayed rejection
    /// carries the pair its own attempt went out with, and acting on it would cool an account, or end a
    /// session's affinity, over entitlements that have since been replaced.
    ///
    /// The snapshot's credential generation lags a rotation by one reload, so a report naming a generation it
    /// has not seen yet is applied: a false drop loses a cooldown the registry wanted, while a false keep
    /// records one a moment before the reload would have made it obviously right.
    fn superseded(&self, account_id: &str, generations: Generations) -> bool {
        let snapshot = self.snapshot();
        let Some(account) = holder(&snapshot, account_id, generations.incarnation) else {
            return true;
        };
        if account.lifecycle_generation != generations.lifecycle {
            tracing::debug!(account = %account_id, "a report named a lifecycle the account has moved past");
            return true;
        }
        if snapshot
            .credential_generation(account_id)
            .is_some_and(|current| current > generations.credential)
        {
            tracing::debug!(account = %account_id, "a report named a credential the account has replaced");
            return true;
        }
        false
    }

    fn moved_past(&self, account_id: &str, incarnation: u64) -> bool {
        let snapshot = self.snapshot();
        holder(&snapshot, account_id, incarnation).is_none()
    }

    /// A pin report is keyed on the model the state holds the pin under, whichever spelling the report named.
    fn canonical_pin(&self, pin: &mut PinRef) -> PinKey {
        pin.model = self.state.canonical(&pin.model).to_string();
        pin.key()
    }

    /// A failover's invalidation of the pin under `key` on `account_id`: the row leaves the state with the `released`
    /// mark it carried, and its entry stands for the session's landing under `reason` and `cause`. It also keeps a
    /// lapsed agent's record of the row, as an idle expiry does, because the entry ends after `MIGRATION_WINDOW_MS` and
    /// a session whose failover found no account can come back later. A row that nothing renewed since its placement
    /// served nothing, so where a record stands under its key already, that record stays: it names the account that
    /// served the session last. Answers the writes of the loss: the pin's delete, and the record that the row leaves
    /// where the snapshot holds the key's pool. A row whose session holds account state stays, and the function answers
    /// an empty list.
    fn invalidate_failover(
        &mut self,
        pin: &PinRef,
        key: PinKey,
        account_id: &str,
        reason: &'static str,
        cause: Option<MoveCause>,
    ) -> Vec<StateWrite> {
        // Read ahead of the take, which drops the renewal with the row.
        let record_stays =
            !self.state.renewed_since_placement(&key) && self.state.lapsed_agent(&key).is_some();
        let Some(row) = self.state.invalidate_pin(pin, account_id) else {
            return Vec::new();
        };
        let now = (self.clock)();
        let snapshot = self.snapshot();
        if let Some(event) = released_mark(&snapshot, &row, now) {
            self.emit(event);
        }
        let writes = if record_stays {
            vec![StateWrite::DeletePin(key.clone())]
        } else {
            self.lapse_pin(&snapshot, key.clone(), &row, now)
        };
        self.invalidated.insert(
            key,
            Invalidated {
                row,
                life: Life::Failover {
                    reason,
                    at: now,
                    cause,
                },
            },
        );
        writes
    }

    /// Keeps the lapsed agent's record that `row` leaves behind where the snapshot holds the key's pool, and answers
    /// the writes of the pin's end: the delete of `key` and that record.
    fn lapse_pin(
        &mut self,
        snapshot: &RegistrySnapshot,
        key: PinKey,
        row: &PinRow,
        now: i64,
    ) -> Vec<StateWrite> {
        let pool = snapshot.key_pool(&key.key_id);
        let mut writes = vec![StateWrite::DeletePin(key)];
        if let Some(pool) = pool {
            let record = self.state.lapsed_record_of(pool, row, now);
            self.state.keep_lapsed_agent(record.clone());
            writes.push(StateWrite::UpsertLapsedAgent(record));
        }
        writes
    }

    /// Starts the one registry load, which answers every reload waiting now. Off the loop: a selection is answered
    /// while the load runs, and a burst of reloads costs two loads at most (the one running, and one more for the
    /// writes that may postdate its read transaction).
    fn start_load(&mut self) {
        // A strong sender held by the task itself would keep the receiver alive after the last handle is gone, and
        // the loop with it; this one lives as long as the load. A refused upgrade means no handle is left, so
        // nothing waits on the answer either.
        let Some(tx) = self.handle_tx.upgrade() else {
            return;
        };
        self.load_waiters = Some(std::mem::take(&mut self.reload_waiters));
        let store = self.store.clone();
        let started_at = (self.clock)();
        // The blocking load runs under a task that awaits it, so a panic in the load still sends its `Swap` and
        // no reload waits on an answer that never comes.
        tokio::spawn(async move {
            let loaded = match tokio::task::spawn_blocking(move || {
                store.load_registry().map(|load| {
                    // Compiled here on the blocking thread, so no pattern compiles on the router task.
                    let guardrails = crate::CompiledGuardrails::build(&load);
                    (load, guardrails, store.digest_key())
                })
            })
            .await
            {
                Ok(Ok(loaded)) => Ok(loaded),
                Ok(Err(error)) => {
                    tracing::error!(
                        %error,
                        "the registry could not be reloaded, so the previous snapshot stays in force"
                    );
                    Err(error.to_string())
                }
                Err(error) => {
                    tracing::error!(%error, "the registry load panicked, so the previous snapshot stays in force");
                    Err(error.to_string())
                }
            };
            let _ = tx.send(Command::Swap { loaded, started_at }).await;
        });
    }

    /// The in-memory half of a reload: the load becomes the snapshot under the next revision, the streams of a
    /// departed holder end, and what the registry no longer holds is purged.
    fn swap(
        &mut self,
        load: RegistryLoad,
        guardrails: crate::CompiledGuardrails,
        digest_key: [u8; 32],
        loaded_at: i64,
    ) {
        let previous = self.snapshot();
        let mut built =
            RegistrySnapshot::from_load(load, digest_key, loaded_at, previous.revision + 1)
                .with_guardrails(guardrails);
        built.carry_learned_organizations(&previous);
        let next = Arc::new(built);
        // A pause is not a reason to cancel: `enabled` governs routing and probes only, and an admitted request
        // finishes on its account. A disconnect or a deletion takes the credential away, so its streams end,
        // and so do those of a holder deleted and created again under its id since the previous snapshot.
        // Samples, charges, the marks of a close at a line, pending drops and spent announcements are keyed by id
        // alone, so a moved holder's go here, before the purge.
        for account in previous.accounts() {
            let held = next.holder(&account.id, account.incarnation);
            let moved = held.is_none();
            let present = held.is_some_and(|a| {
                !matches!(a.state, AccountState::Disconnected | AccountState::Unpaired)
            });
            if !present {
                if let Some(token) = self.cancel.remove(&account.id) {
                    token.cancel();
                }
            }
            if moved {
                self.state.forget_sample(&account.id);
                self.pending_drops.retain(|(id, _), _| *id != account.id);
                self.spent_announced.retain(|(id, _), _| *id != account.id);
            }
        }
        // The operator's Clear reaches the router as a store write and a reload, never as a report.
        self.state.reconcile_funding_retries(&next);
        *self.snapshot.write().expect("snapshot lock poisoned") = next;
        // Pins of a deleted key or pool, everything held against an account the registry no longer has, and
        // a cooldown past its deadline go now rather than at the next tick. An account that left its pool is
        // not one of them: `select` step 1 decides that per request, since a request of the hold class keeps
        // such a pin by design.
        self.purge();
    }

    /// Publishes a copy of the snapshot that holds `organization` as the one learned for the account's holder of
    /// `incarnation`, under the next revision.
    fn republish_learned(&mut self, account_id: &str, incarnation: u64, organization: &str) {
        let previous = self.snapshot();
        let mut next = (*previous).clone();
        next.learn_organization(account_id, incarnation, organization);
        next.revision = previous.revision + 1;
        *self.snapshot.write().expect("snapshot lock poisoned") = Arc::new(next);
    }

    fn token(&mut self, account_id: &str) -> &CancellationToken {
        self.cancel.entry(account_id.to_string()).or_default()
    }

    /// The three steps a release takes wherever it starts: drop the row, say what released it, and delete it.
    /// The purge tick has its own, because it clears a batch the state already dropped.
    fn release_cooldown(
        &mut self,
        account_id: String,
        scope: CooldownScope,
        cause: &'static str,
    ) -> bool {
        let cleared = self.state.clear_cooldown(&account_id, &scope);
        if cleared {
            self.emit(RouterEvent::CooldownCleared {
                account_id: account_id.clone(),
                scope: scope.clone(),
                cause,
                at: (self.clock)(),
            });
            self.write(vec![StateWrite::DeleteCooldown(account_id, scope)]);
        }
        cleared
    }

    /// Opens the observation of a selection that landed the session under `key` on another account than the one it
    /// stood on, where the sum of the row or the record it stood on for the account it left is above zero and the
    /// snapshot still holds that account's holder, in place of the key's open one. A selection that sets the sums to
    /// zero drops the key's open observation, landing or not.
    fn observe_landing(
        &mut self,
        key: &PinKey,
        stood_on: Option<Stood<'_>>,
        request: &SelectRequest,
    ) {
        // A compacted prompt holds no earlier block, so its answer drops none: it would close an earlier landing's
        // observation with a false `kept`, or with a false bound where it carries no member, and teach a landing's
        // pair a false `kept`. The selection hands such a landing its sums at zero, so it opens no observation.
        let zeroed = match &stood_on {
            Some(Stood::Row(row)) => zeroes_sums(Some(row), request),
            Some(Stood::Lapsed(record)) => zeroes_lapsed_sums(record, request),
            None => zeroes_sums(None, request),
        };
        if zeroed {
            self.state.take_observation(key);
            return;
        }
        let (Some(stood_on), Some(landed)) = (stood_on, self.state.pin(key)) else {
            return;
        };
        let (epoch, account_id, incarnation, last_prompt, sums) = match stood_on {
            Stood::Row(row) => (
                Some(row.epoch),
                &row.account_id,
                row.incarnation,
                row.last_input_tokens,
                &row.thinking_sums,
            ),
            Stood::Lapsed(record) => (
                None,
                &record.account_id,
                record.incarnation,
                record.last_input_tokens,
                &record.thinking_sums,
            ),
        };
        if epoch == Some(landed.epoch) {
            return;
        }
        let moved = landed.account_id != *account_id;
        let held = sums.get(account_id).map_or(0, |sum| sum.tokens);
        // A failover's waiting row can name a holder the id has moved past since the purge last ran, and a lapsed
        // agent's record one the id moved past since its pin left, and the answer would teach the pair under that
        // holder: the test the purge's `retain` applies to an open observation.
        if moved && held > 0 && holder(&self.snapshot(), account_id, incarnation).is_some() {
            self.state.open_observation(
                key,
                Observation {
                    left: account_id.clone(),
                    left_incarnation: incarnation,
                    last_prompt,
                },
            );
        }
    }

    /// The actions of a selection of the main agent's request on the pin under `key`, in their order: `pin_moved` with
    /// the end of the slow-down period that the move leaves, then `bind_ended` or `bound`, then `bound_account_full`.
    /// Each compares `stood_on`, the row or the record the session stood on before the selection, with the row under
    /// the key after it. A row or a record that only helper calls used is no landing of the conversation and holds no
    /// bind, so it counts as none. `left` is the open span on the account of the row under the key ahead of the
    /// selection, with the pin's totals in it.
    #[allow(clippy::too_many_arguments)]
    fn pin_actions(
        &mut self,
        snapshot: &RegistrySnapshot,
        key: &PinKey,
        stood_on: Option<Stood<'_>>,
        request: &SelectRequest,
        result: &SelectResult,
        landing: Option<LandingFigures>,
        left: Option<SlowDownTotals>,
    ) -> Vec<PinActionKind> {
        let Some(after) = self.state.pin(key) else {
            return Vec::new();
        };
        let stood = stood_on.filter(|stood| !stood.auxiliary_only());
        let selection = match result {
            SelectResult::Selected(selection) => Some(selection),
            SelectResult::Exhausted(_) | SelectResult::Held(_) | SelectResult::Refused(_) => None,
        };
        let conversation = carries_conversation(request);
        let now = request.now;
        let mut kinds = Vec::new();
        if let (Some(selection), Some(stood), Some(landing)) = (selection, stood, landing) {
            // A helper call can move the conversation's pin, so the move off a row is recorded whichever request of the
            // main agent made it. Only a conversation request returns from a lapsed agent's record.
            if stood.account_id() != after.account_id
                && (matches!(stood, Stood::Row(_)) || conversation)
            {
                kinds.push(PinActionKind::PinMoved {
                    rule: selection.trace.moved.unwrap_or("expired"),
                    account_id: after.account_id.clone(),
                    // A cold cache costs the pin's own account the same write, so the move rewrote nothing of its own.
                    rewrite_tokens: if stood.cold(now) {
                        0
                    } else {
                        landing.rewrite_tokens
                    },
                    dropped_thinking_tokens: landing.dropped_thinking_tokens,
                });
                // `left` reads the row under the key, which a failover's landing and a return off a record lack.
                kinds.extend(left.map(|totals| slow_down_ended(totals, now)));
            }
        }
        if conversation {
            let before = stood.and_then(|stood| stood.bind());
            match (before, after.bind.as_ref()) {
                (_, Some(bind)) if before != Some(bind) => {
                    let (own, moves) = session_runways(
                        &self.state,
                        snapshot,
                        Stood::Row(after),
                        now,
                        request.fallback_ms,
                    );
                    kinds.push(PinActionKind::Bound {
                        bind: bind.clone(),
                        own_ms: own.and_then(|own| own.runway_ms),
                        best_move_ms: longest_runway(moves.iter().map(|read| read.runway_ms)),
                    });
                }
                (Some(ended), None) => kinds.push(PinActionKind::BindEnded {
                    class: ended.class,
                    cause: ended.start.as_ref().map(|start| start.cause.kind),
                }),
                _ => {}
            }
        }
        // The task reads the runway at the pin's own requests alone, so the mark holds the window and the reset of the
        // reading that raised the action: a window that resets and fills again between two requests is never read
        // above 0, and only its other reset tells the second fall from the first.
        if selection.is_some() && conversation {
            let full = after
                .held()
                .then(|| snapshot.key_pool(&after.key_id))
                .flatten()
                .and_then(|pool| {
                    standing_runway(
                        &self.state,
                        snapshot,
                        pool,
                        &after.account_id,
                        &after.model,
                        now,
                    )
                });
            let mark = match full {
                Some((Some(0), Some(window))) => {
                    let read = (window.window.clone(), window.reset_at);
                    // A head and a poll of one window name its reset up to a second apart.
                    let marked = self.state.full_mark(key).is_some_and(|(marked, reset)| {
                        *marked == window.window
                            && match (*reset, window.reset_at) {
                                (Some(marked), Some(read)) => same_reset(marked, read),
                                (marked, read) => marked == read,
                            }
                    });
                    if !marked {
                        kinds.push(PinActionKind::BoundAccountFull {
                            window: window.window,
                            state: if reads_spent(window.utilization) {
                                FullState::Spent
                            } else {
                                FullState::Ceiling
                            },
                            reset_at: window.reset_at,
                        });
                    }
                    Some(read)
                }
                _ => None,
            };
            self.state.set_full_mark(key, mark);
        }
        kinds
    }

    /// The start of the reset hold that the selection of `request` stood on the pin under `key`. The task took each
    /// hold of the request off the pin ahead of the selection, so one that stands under its id is the selection's own.
    fn reset_started(&self, key: &PinKey, request: &SelectRequest) -> Option<PinActionKind> {
        let hold = self
            .state
            .reset_hold(key)
            .filter(|hold| hold.request_id == request.request_id)?;
        Some(PinActionKind::HoldStarted {
            reason: HoldReason::Reset,
            window: hold.window.clone(),
            until: Some(hold.until),
        })
    }

    fn announce(&self, key: &PinKey, at: i64, kinds: Vec<PinActionKind>) {
        for kind in kinds {
            // A send with no receiver means nothing, as for `emit`.
            let _ = self.actions.send(PinAction {
                key_id: key.key_id.clone(),
                session_id: key.session_id.clone(),
                at,
                kind,
            });
        }
    }

    fn purge(&mut self) {
        let snapshot = self.snapshot();
        let now = (self.clock)();
        // A ticket whose guard's drop never reached the table: a panic, or a stream past the relay's idle bound
        // with no bound of its own.
        self.state.in_flight().expire(now);
        // A booking whose request's end never reached the task, under the same bound.
        for (request_id, reservation) in self.state.expire_reservations(now) {
            self.emit(RouterEvent::ReservationExpired {
                account_id: reservation.account_id,
                request_id,
                attempt: reservation.attempt,
                cause: "timeout",
                shares: reservation.rewrite,
                age_ms: now - reservation.booked_at,
                at: now,
            });
        }
        let purged = self.state.purge(&snapshot, now);
        self.slow_down_edges(now);
        tracing::debug!(
            affinity = purged.affinity.len(),
            cooldowns = purged.cooldowns.len(),
            pins = purged.pins.len(),
            "purged expired and orphaned routing state"
        );
        let lapsed: Vec<_> = self
            .invalidated
            .extract_if(|_, entry| !entry.within(now, &snapshot))
            .collect();
        // A failover's entry leaves in silence, while a deleted account's trace writes the expiry its purge held back.
        for (key, entry) in lapsed {
            if let Some(event) = entry.expiry(&key, &snapshot, now) {
                self.emit(event);
            }
        }
        for (account_id, scope) in &purged.cooldowns {
            self.emit(RouterEvent::CooldownCleared {
                account_id: account_id.clone(),
                scope: scope.clone(),
                cause: "expired",
                at: now,
            });
        }
        let mut pin_ends = Vec::with_capacity(purged.pins.len());
        for (row, reason) in &purged.pins {
            let key = row.key();
            let pool_id = key_pool_id(&snapshot, &row.key_id);
            self.emit(RouterEvent::pin_expired(
                &key,
                &row.account_id,
                vec![*reason],
                pool_id.clone(),
                now,
            ));
            if let Some(event) = cleared_mark(row, "released", pool_id, now) {
                self.emit(event);
            }
            pin_ends.push(StateWrite::DeletePin(key));
        }
        pin_ends.extend(
            purged
                .lapsed_ended
                .into_iter()
                .map(StateWrite::DeleteLapsedAgent),
        );
        pin_ends.extend(purged.lapsed.into_iter().map(StateWrite::UpsertLapsedAgent));
        // A deleted account's pin that would still stand writes no expiry: the session's next request that takes a
        // pin lands on it as a move off the account.
        for row in purged.traced {
            let key = row.key();
            if let Some(event) = released_mark(&snapshot, &row, now) {
                self.emit(event);
            }
            pin_ends.push(StateWrite::DeletePin(key.clone()));
            self.invalidated.insert(
                key,
                Invalidated {
                    row,
                    life: Life::Pin,
                },
            );
        }
        let restored = !std::mem::replace(&mut self.purged, true);
        self.clock_resets(now, restored);
        self.wind_downs(&snapshot, now, restored);
        self.expiries(&snapshot, &purged.affinity_lapses, now);
        // An entry whose lapse wrote its event leaves without a second one, and an entry that the cache never
        // confirmed held no warm prefix.
        let left_warm: Vec<PurgedEntry> = purged
            .affinity_entries
            .into_iter()
            .filter(|purged| purged.entry.ttl_ms > 0 && !purged.entry.lapse_fired)
            .collect();
        self.expiries(&snapshot, &left_warm, now);
        let mut writes: Vec<StateWrite> = purged
            .cooldowns
            .into_iter()
            .map(|(a, s)| StateWrite::DeleteCooldown(a, s))
            .collect();
        writes.extend(pin_ends);
        if !purged.affinity.is_empty() {
            writes.push(StateWrite::DeleteAffinity(purged.affinity));
        }
        // A refresh moves an entry's time in place and is written with the purge's batch, so a crash loses at
        // most one tick of them; a reload past the idle TTL would otherwise drop a live conversation's entries.
        let refreshed = self
            .state
            .affinity()
            .write()
            .expect("affinity lock poisoned")
            .drain();
        if !refreshed.is_empty() {
            writes.push(StateWrite::UpsertAffinity(refreshed));
        }
        // One cut over every pool, the longest dwell's: a faster pool's round stays on disk while a slower pool that
        // holds the account can still read the account's stamp from it after a restart. With no pool, nothing reads
        // a round.
        let longest_dwell_ms = snapshot.pools().map(shed_dwell_ms).max().unwrap_or(0);
        writes.push(StateWrite::PurgeShedRounds {
            before: now - longest_dwell_ms,
        });
        writes.push(StateWrite::PurgeModelWeekHours {
            before: oldest_kept_hour(now),
        });
        // The fenced upsert keeps a previous holder's window rows off disk; this sweep is the backstop, so none that
        // got there anyway outlives a tick.
        writes.push(StateWrite::PurgeStaleWindows);
        self.write(writes);
    }

    /// Whether a plan window's new reading shows the window started again ahead of the stored reset's turn: the stored
    /// reset lies more than `RESET_SLACK_MS` past the reading's own instant, the figure fell by a whole point or more,
    /// and the reading names a reset more than `RESET_SLACK_MS` after the stored one or, as a poll's reading of the
    /// 5-hour window, named none (`unnamed`). A poll taken ahead of the account's first request on a restarted window
    /// names no reset. A poll's reading comes as the poll delivered it, ahead of `held_at_the_wall`, which moves its
    /// figure inside the poll's rounded percent, so the fall counts the whole points the poll named. `window_edges`
    /// reads a later reset as a slide with no reset event, and the fall tells a plan change or a used limit reset from
    /// an idle 5-hour window's slide at 0.
    fn restarted_ahead_of_turn(
        stored: &WindowReading,
        reading: &WindowReading,
        unnamed: bool,
    ) -> bool {
        let Some(reset_at) = stored.reset else {
            return false;
        };
        (unnamed
            || reading
                .reset
                .is_some_and(|next| later_reset(reset_at, next)))
            && !reached(reset_at, reading.observed_at)
            && whole_points(stored.utilization) - whole_points(reading.utilization) >= 1
    }

    /// The edges a plan window's new reading crosses against the stored one: its reset passing, which a reading
    /// names with no reset where taken past it, or with a later reset where taken within `RESET_SLACK_MS` of it or
    /// past it, then the window cleared, which a reading under 1.0 names over one at 1.0 or above with no reset
    /// passed, or over a wall the prediction announced in the reading's cycle, from `predicted`, the stored reading's
    /// prediction before this one replaced it, or the window spent, which a reading at 1.0 or above names over one
    /// under it, or over any one where it names the next reset after a passed one.
    #[allow(clippy::too_many_arguments)]
    fn window_edges(
        &mut self,
        account_id: &str,
        window: &str,
        stored: Option<&WindowReading>,
        predicted: Option<f64>,
        reading: &WindowReading,
        source_request_id: Option<&str>,
        now: i64,
    ) {
        let passed = stored.and_then(|stored| {
            let reset_at = stored.reset?;
            let next_reset = match reading.reset {
                // A reset is passed once the reading's own instant has passed it, within the slack. An idle account's
                // 5-hour reset slides later with every poll, so a reading taken more than `RESET_SLACK_MS` ahead of the
                // stored reset that names a later one replaces it with no reset event.
                Some(next) => (later_reset(reset_at, next)
                    && reached(reset_at, reading.observed_at))
                .then_some(Some(next)),
                // The reading replaces the stored one whole, so the clock walk would never see this reset: it is
                // announced here or nowhere.
                None => (reset_at <= reading.observed_at).then_some(None),
            }?;
            Some((stored.utilization, reset_at, next_reset))
        });
        if let Some((utilization_before, reset_at, next_reset)) = passed {
            if self.announce_reset(account_id, window, reset_at) {
                self.emit(RouterEvent::WindowReset {
                    account_id: account_id.to_string(),
                    window: window.to_string(),
                    utilization_before,
                    reset_at,
                    next_reset,
                    observed: "sample",
                    restored: false,
                    at: now,
                    plan: stored.and_then(|stored| stored.plan.clone()),
                    tier: stored.and_then(|stored| stored.tier.clone()),
                });
            }
            // A wall announced under the passed reset that goes on into the window open past it is the same wall: its
            // announcement moves to the reset's passing, so its clamp runs from here and it is announced no second
            // time. A reading below the wall leaves the old cycle's announcement standing, and a reading at the wall
            // that names the next reset is that cycle's own wall, announced below.
            let key = (account_id.to_string(), window.to_string());
            let goes_on =
                utilization_before >= 1.0 && reading.utilization >= 1.0 && next_reset.is_none();
            if goes_on
                && self
                    .spent_announced
                    .get(&key)
                    .is_some_and(|(announced, _)| {
                        announced.is_some_and(|announced| same_reset(announced, reset_at))
                    })
            {
                self.spent_announced.insert(key, (reading.reset, now));
            }
        }
        // The clear leaves the reset to the next sample or the clock walk, and the wall's announcement, the
        // prediction's or a sample's, leaves with it, so a reading back at the limit under the same reset is spent
        // again.
        if let Some(stored) = stored.filter(|stored| stored.utilization >= 1.0) {
            if reading.utilization < 1.0 && passed.is_none() {
                self.spent_announced
                    .remove(&(account_id.to_string(), window.to_string()));
                self.emit(RouterEvent::WindowCleared {
                    account_id: account_id.to_string(),
                    window: window.to_string(),
                    utilization_before: stored.utilization,
                    utilization: reading.utilization,
                    // A reading that names no reset before the stored one passed stands under the stored reset.
                    reset: reading.reset.or(stored.reset),
                    source: reading.source,
                    source_request_id: source_request_id.map(String::from),
                    at: now,
                });
            }
        } else if reading.utilization < 1.0 {
            // A wall the prediction announced over a stored reading under it clears as a stored reading's fall does,
            // from the prediction's figure, once a reading of the announced cycle reads the window under its limit. The
            // announcement a reading below the wall left standing past its reset is another cycle's and clears nothing.
            let key = (account_id.to_string(), window.to_string());
            let reset = reset_under(stored, reading);
            let announced = self
                .spent_announced
                .get(&key)
                .is_some_and(|announced| same_cycle(*announced, reset, now, window));
            if let Some(before) = predicted.filter(|_| announced) {
                self.spent_announced.remove(&key);
                self.emit(RouterEvent::WindowCleared {
                    account_id: account_id.to_string(),
                    window: window.to_string(),
                    utilization_before: before,
                    utilization: reading.utilization,
                    reset,
                    source: reading.source,
                    source_request_id: source_request_id.map(String::from),
                    at: now,
                });
            }
        }
        // A wall the prediction or an earlier sample announced is not announced again by a reading of its cycle, and
        // a reading that names no reset before the stored reset passed stands under that one.
        let reset = reset_under(stored, reading);
        let announced = self
            .spent_announced
            .get(&(account_id.to_string(), window.to_string()))
            .is_some_and(|announced| same_cycle(*announced, reset, now, window));
        // A reading at the wall that names the reset after a passed one is a new wall, over a stored reading at the
        // wall too.
        let next_cycle = matches!(passed, Some((_, _, Some(_))));
        if (next_cycle || stored.is_none_or(|stored| stored.utilization < 1.0))
            && reading.utilization >= 1.0
            && !announced
        {
            // Recorded as the prediction records its own, so a repeat of this cycle announces nothing whichever
            // source announced first.
            self.spent_announced.insert(
                (account_id.to_string(), window.to_string()),
                (reading.reset, now),
            );
            self.emit(RouterEvent::WindowSpent {
                account_id: account_id.to_string(),
                window: window.to_string(),
                utilization: reading.utilization,
                reset: reading.reset,
                source: reading.source,
                source_request_id: source_request_id.map(String::from),
                at: now,
            });
        }
    }

    /// The fall of a weekly window under one reset, read beside `window_edges`. The stored reading has to name a reset
    /// the new reading still stands under, since without one a fall under one reset reads like a new window. The first
    /// reading that shows a fall of more than `WINDOW_DROP_POINTS`, a head or a poll, emits nothing: it keeps the
    /// stored figure, its reset, its pair and its own instant as the window's pending drop, which a later head leaves
    /// as it is. A head holds its fall since a head after a use reads 0.00 before the upstream's own figure settles,
    /// and each reading holds it for the account's profile read, which the first reading asks for. A later poll under
    /// that reset reads the pending figure in place of the stored one: one that shows no fall clears it, and one that
    /// shows the fall writes the event once the read has answered or `DROP_WAIT_MS` has passed, and otherwise keeps it
    /// and asks for the read again. A reading past the pending reset, or under another, clears it. Answers whether the
    /// reading asks for the read: the first reading of a fall, and each poll that keeps one.
    fn window_drop(
        &mut self,
        account_id: &str,
        window: &str,
        stored: Option<&WindowReading>,
        reading: &WindowReading,
        poll: bool,
        now: i64,
    ) -> bool {
        if !is_weekly_window(window) {
            return false;
        }
        let key = (account_id.to_string(), window.to_string());
        let pending = self
            .pending_drops
            .remove(&key)
            .filter(|pending| stands_under(pending.reset, reading));
        let before = match pending {
            Some(pending) if !poll => {
                self.pending_drops.insert(key, pending);
                return false;
            }
            Some(pending) => pending,
            None => {
                let Some((stored, reset)) = stored.and_then(|stored| {
                    let reset = stored.reset.filter(|reset| stands_under(*reset, reading))?;
                    Some((stored, reset))
                }) else {
                    return false;
                };
                PendingDrop {
                    utilization_before: stored.utilization,
                    reset,
                    plan: stored.plan.clone(),
                    tier: stored.tier.clone(),
                    first_seen_at: now,
                    answered: false,
                }
            }
        };
        if whole_points(before.utilization_before) - whole_points(reading.utilization)
            <= WINDOW_DROP_POINTS
        {
            return false;
        }
        // The event says whether the pair changed, so it waits for the one read that can know, and no longer than the
        // span over which a drop still joins its claim.
        let due = before.answered || now.saturating_sub(before.first_seen_at) >= DROP_WAIT_MS;
        if !due {
            self.pending_drops.insert(key, before);
            return true;
        }
        let pair_changed = side_changed(before.plan.as_deref(), reading.plan.as_deref())
            || side_changed(before.tier.as_deref(), reading.tier.as_deref());
        self.emit(RouterEvent::WindowDropped {
            account_id: account_id.to_string(),
            window: window.to_string(),
            utilization_before: before.utilization_before,
            utilization: reading.utilization,
            reset: before.reset,
            plan: before.plan,
            tier: before.tier,
            pair_changed,
            fell_at: before.first_seen_at,
            at: now,
        });
        false
    }

    /// The sample as the routing reads it. A plan window's reading that names no reset, taken before the stored
    /// reading's reset passed, is of that reset's cycle and takes that reset, raised or not, so the reading the fold
    /// stores keeps it and the next edge reads it passed. A reading within `SPENT_MARGIN` of 1.0 over a stored reading
    /// at the wall under the same reset cycle is then raised to the stored utilization with its own instant and source,
    /// so a head after a poll at 1.0 neither clears the window nor lets the next poll announce the wall again. The
    /// cycle is the announcement's for the account and window where one stands and the stored reading's reset and
    /// instant where none does, and since no raised reading moves the announcement's instant, readings with no reset on
    /// either side are held for the window's length from it and no longer. A reading under the margin is a real clear
    /// and lands at its own utilization, so `window_edges` reads the window cleared and forgets the announcement, and
    /// the next crossing announces anew. A reading of another cycle lands as read. Only a reading newer than the stored
    /// one counts, since the fold drops any other: an older reading, or one of the stored instant, goes to the fold as
    /// read. Then a reading under the stored reading's reset takes the router's own figure, the stored figure plus the
    /// charges booked since, where that figure lies inside the span the reading's percent names, else the nearer edge of
    /// that span, and the fold stores it as it comes. A head truncates its percent, so its span runs from its figure to
    /// `HEAD_PERCENT` over it, and a poll rounds its percent, so its span runs `HALF_PERCENT` to each side of its
    /// figure. A reading of a stored figure at the wall, or more, a raised one among them, keeps its figure.
    fn held_at_the_wall(
        &self,
        account_id: &str,
        mut sample: UtilizationSample,
        stored: &HashMap<String, WindowReading>,
        now: i64,
    ) -> UtilizationSample {
        let poll = sample.poll;
        for (window, reading) in sample.windows.iter_mut() {
            let Some(stored) = stored.get(window) else {
                continue;
            };
            if reading.observed_at <= stored.observed_at {
                continue;
            }
            let reset = reset_under(Some(stored), reading);
            reading.reset = reset;
            if stored.utilization >= 1.0 && reading.utilization < 1.0 {
                let anchor = self
                    .spent_announced
                    .get(&(account_id.to_string(), window.to_string()))
                    .copied()
                    .unwrap_or((stored.reset, stored.observed_at));
                if reading.utilization >= 1.0 - SPENT_MARGIN
                    && same_cycle(anchor, reset, now, window)
                {
                    reading.utilization = stored.utilization;
                }
            }
            let one_reset = stored.reset.is_some_and(|held| stands_under(held, reading));
            // The hold just raised a reading inside the margin to a stored figure at the wall, so the raised figure
            // stands as the stored one. A real reading of that figure or more stands as read too, which leaves out at
            // most a point of charges on a figure past the wall.
            if !one_reset
                || (stored.utilization >= 1.0 && reading.utilization >= stored.utilization)
            {
                continue;
            }
            let own = stored.utilization
                + self.state.charged_between(
                    account_id,
                    window,
                    stored.observed_at,
                    reading.observed_at,
                );
            let (low, high) = if poll {
                (
                    reading.utilization - HALF_PERCENT,
                    reading.utilization + HALF_PERCENT,
                )
            } else {
                (reading.utilization, reading.utilization + HEAD_PERCENT)
            };
            reading.utilization = own.clamp(low, high);
        }
        sample
    }

    /// Announces the window spent when the router's own figure took its prediction from `before`, under 1.0, to 1.0 or
    /// above: a charge, or a booking the usage has not replaced yet. Once per account, window and reset cycle (a wall
    /// with no reset counts through its window's length), so a later charge of the same cycle announces nothing.
    fn predicted_spent(
        &mut self,
        account_id: &str,
        window: &str,
        before: f64,
        request_id: &str,
        at: i64,
    ) {
        let Some(reading) = self.state.predicted(account_id, window, at) else {
            return;
        };
        if before >= 1.0 || reading.utilization < 1.0 {
            return;
        }
        let key = (account_id.to_string(), window.to_string());
        if self
            .spent_announced
            .get(&key)
            .is_some_and(|announced| same_cycle(*announced, reading.reset, at, window))
        {
            return;
        }
        self.spent_announced.insert(key, (reading.reset, at));
        self.emit(RouterEvent::WindowSpent {
            account_id: account_id.to_string(),
            window: window.to_string(),
            utilization: reading.utilization,
            reset: reading.reset,
            source: WindowSource::Predicted,
            source_request_id: Some(request_id.to_string()),
            at,
        });
    }

    /// Whether `reset_at` is a reset not yet announced for the account and window, recording it when it is: the
    /// sample edge and the clock walk both ask, so one passing reset is announced once whichever sees it first.
    fn announce_reset(&mut self, account_id: &str, window: &str, reset_at: i64) -> bool {
        let key = (account_id.to_string(), window.to_string());
        if self
            .reset_announced
            .get(&key)
            .is_some_and(|&announced| same_reset(announced, reset_at))
        {
            return false;
        }
        self.reset_announced.insert(key, reset_at);
        true
    }

    /// Every stored plan reading whose reset the clock has passed with no newer sample, announced once.
    fn clock_resets(&mut self, now: i64, restored: bool) {
        let passed: Vec<(String, String, WindowReading, i64)> = self
            .state
            .samples()
            .into_iter()
            .flat_map(|(account_id, sample)| {
                sample
                    .windows
                    .into_iter()
                    .filter_map(move |(window, reading)| {
                        let reset_at = reading.reset.filter(|reset| *reset <= now)?;
                        is_plan_window(&window)
                            .then(|| (account_id.clone(), window, reading, reset_at))
                    })
            })
            .collect();
        for (account_id, window, reading, reset_at) in passed {
            if self.announce_reset(&account_id, &window, reset_at) {
                self.emit(RouterEvent::WindowReset {
                    account_id,
                    window,
                    utilization_before: reading.utilization,
                    reset_at,
                    next_reset: None,
                    observed: "clock",
                    restored,
                    at: now,
                    plan: reading.plan,
                    tier: reading.tier,
                });
            }
        }
        // An account whose readings left takes what was announced for it along.
        self.reset_announced
            .retain(|(account_id, _), _| self.state.sample(account_id).is_some());
    }

    /// Every pool member inside its wind-down now that was not at the last tick, announced once while it stays.
    fn wind_downs(&mut self, snapshot: &RegistrySnapshot, now: i64, restored: bool) {
        let mut winding = HashSet::new();
        for pool in snapshot.pools() {
            let minutes = pool.failover.wind_down_minutes;
            for member in snapshot.members(&pool.id) {
                let Some(term) = snapshot.term(&member.account_id) else {
                    continue;
                };
                // A canceled term past its end still reads as winding down. Its account has ended, which is no start.
                let Some(ends_at) = term::end_of(term, now).filter(|&end| {
                    now >= term::wind_down_start(end, minutes) && !term::ended(term, now)
                }) else {
                    continue;
                };
                let key = (pool.id.clone(), member.account_id.clone());
                if !self.winding.contains(&key) {
                    self.emit(RouterEvent::WindDownStarted {
                        account_id: member.account_id.clone(),
                        pool_id: pool.id.clone(),
                        ends_at,
                        wind_down_minutes: minutes,
                        end_source: if matches!(term.cancellation, Cancellation::On { .. }) {
                            "canceled"
                        } else {
                            "trial"
                        },
                        restored,
                        at: now,
                    });
                }
                winding.insert(key);
            }
        }
        self.winding = winding;
    }

    /// One expiry per root and account from the entries that one call hands it: the warm entries whose own cache
    /// lifetime ended, or the entries that the purge removed while still warm, at the pool's affinity TTL or with
    /// their account. Each names how many, the largest of them, and `incarnation` when any left with its account
    /// rather than its age.
    fn expiries(&self, snapshot: &RegistrySnapshot, purged: &[PurgedEntry], now: i64) {
        let mut groups: BTreeMap<(&str, &str), Vec<&PurgedEntry>> = BTreeMap::new();
        for purged in purged {
            groups
                .entry((&purged.entry.root, &purged.entry.account_id))
                .or_default()
                .push(purged);
        }
        for ((root, account_id), entries) in groups {
            // A chain's message entries all carry the size of the report that wrote them, so the deeper of two
            // equal ones stands for the root.
            let Some(deepest) = entries
                .iter()
                .max_by_key(|purged| (purged.entry.prefix_tokens, purged.entry.depth))
            else {
                continue;
            };
            let cause = if entries.iter().any(|purged| purged.cause == "incarnation") {
                "incarnation"
            } else {
                "ttl"
            };
            self.emit(RouterEvent::WarmPrefixExpired {
                account_id: account_id.to_string(),
                key_id: deepest.entry.key_id.clone(),
                root: root.to_string(),
                model: deepest.model.clone(),
                lane: deepest.entry.lane.clone(),
                entries: u32::try_from(entries.len()).unwrap_or(u32::MAX),
                deepest: ExpiredPrefix {
                    tier: deepest.entry.chain.as_str(),
                    depth: deepest.entry.depth,
                    prefix_tokens: deepest.entry.prefix_tokens,
                    ttl_ms: deepest.entry.ttl_ms,
                    account_id: account_id.to_string(),
                    written_at: deepest.entry.written_at,
                },
                cause,
                pool_id: key_pool_id(snapshot, &deepest.entry.key_id),
                at: now,
            });
        }
    }

    fn write(&mut self, writes: Vec<StateWrite>) {
        if writes.is_empty() {
            return;
        }
        // Nothing passes the backlog: a slot that frees between the backlog's offer and a newer write would let
        // the newer write land first, and a pin's upsert behind its own delete puts a released pin back.
        if self.deferred.is_empty() {
            match self.writer.try_reserve() {
                Ok(permit) => {
                    // Counted in before the send, so the writer never counts out a batch this has not counted in.
                    self.writer_status.depth.fetch_add(1, Ordering::Relaxed);
                    permit.send(writes);
                    return;
                }
                Err(mpsc::error::TrySendError::Full(())) => {
                    if !self.writer_status.degraded.swap(true, Ordering::Relaxed) {
                        tracing::warn!(
                            depth = WRITER_DEPTH,
                            "the routing state writer is behind, so writes wait in memory, one per row"
                        );
                    }
                }
                // Only after `drain_writer`, which has landed everything acknowledged before it.
                Err(mpsc::error::TrySendError::Closed(())) => return,
            }
        }
        self.deferred.fold(writes);
        self.writer_status
            .deferred
            .store(self.deferred.len(), Ordering::Relaxed);
    }

    /// Hands the backlog to the channel as one batch once a slot is free.
    fn offer_deferred(&mut self) {
        if self.deferred.is_empty() {
            return;
        }
        match self.writer.try_reserve() {
            Ok(permit) => {
                self.writer_status.depth.fetch_add(1, Ordering::Relaxed);
                permit.send(self.deferred.take());
                self.writer_status.deferred.store(0, Ordering::Relaxed);
                self.writer_status.degraded.store(false, Ordering::Relaxed);
                tracing::info!(
                    "the routing state writer caught up, so the writes held in memory are queued"
                );
            }
            Err(mpsc::error::TrySendError::Full(())) => {}
            // The writer task is gone, so nothing would ever take the backlog. It closes as the loop shuts down,
            // where the loss is expected, so this warns as `drain_writer` does.
            Err(mpsc::error::TrySendError::Closed(())) => {
                let lost = self.deferred.take().len();
                self.writer_status.deferred.store(0, Ordering::Relaxed);
                tracing::warn!(
                    lost,
                    "the routing state writer has stopped, so the writes held in memory are lost"
                );
            }
        }
    }

    /// Resolves once the writer's channel has a free slot, which the next turn's offer takes.
    async fn writer_room(&self) {
        let _ = self.writer.reserve().await;
    }
}

/// A row the backlog keeps one write for.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DeferredKey {
    /// Keyed by the fence as well as the account: a mark under a fence the store has moved past lands nowhere, so
    /// it never replaces one that would land.
    AccountState {
        account_id: String,
        generations: Generations,
    },
    Affinity {
        model: String,
        hash: String,
    },
    Cooldown {
        account_id: String,
        scope: CooldownScope,
    },
    Credits(String),
    /// A lapsed agent's record, apart from `Pin` under the same key: the purge, the release at a client error and a
    /// failover each write a pin's delete and its record's upsert together, and under one key the later write would
    /// replace the delete.
    LapsedAgent(PinKey),
    /// A model week's hour of an account: each write carries the hour's whole sum, so the last one stands for all.
    ModelWeekHour {
        account_id: String,
        window: String,
        hour: i64,
    },
    /// An account's stored organization: a later value replaces the held one, as the store's write does.
    Organization(String),
    Overage(String),
    Pin(PinKey),
    PurgeModelWeekHours,
    PurgeShedRounds,
    PurgeStaleWindows,
    /// A pool's round on an account: a later round replaces the held one, as the store's write does.
    ShedRound {
        pool_id: String,
        account_id: String,
    },
    /// A model's pair of accounts: a later observation replaces the held one, as the store's write does.
    ThinkingBinding {
        model: String,
        account_a: String,
        account_b: String,
    },
    /// A window's row: a held drop and a later held restore of the window keep the last write.
    Window {
        account_id: String,
        window: String,
    },
    WindowSet {
        account_id: String,
    },
}

/// Writes the channel had no room for, the last write per row: a pin's last upsert, delete or end, a lapsed agent's
/// record's last upsert or delete, a window's last upsert or delete, a window set's last upsert per account, a
/// cooldown's last upsert or delete per scope, an overage, credits, organization or account state per account, an
/// affinity row's last upsert or delete per key, a pool's last round per account, a model week hour's last sum, a
/// model's pair's last fact, one round purge, one hour purge, one stale-window sweep, and every rekey in order. A rekey
/// closes the rows before it into a segment of their own, so a pin's write dated after a resolution never lands ahead
/// of the rekey that moved its rows. A round may land on either side of the pin writes held beside it: a mark is read
/// back only for the pin and the epoch its row names.
#[derive(Default)]
struct Deferred {
    /// Oldest first: each closed segment's rows and the rekey that closed it.
    closed: Vec<(HashMap<DeferredKey, StateWrite>, RekeyWrite)>,
    /// The rows written since the last rekey.
    open: HashMap<DeferredKey, StateWrite>,
}

impl Deferred {
    fn is_empty(&self) -> bool {
        self.closed.is_empty() && self.open.is_empty()
    }

    /// The writes held: one per row and one per rekey.
    fn len(&self) -> usize {
        self.closed
            .iter()
            .map(|(rows, _)| rows.len() + 1)
            .sum::<usize>()
            + self.open.len()
    }

    fn fold(&mut self, writes: Vec<StateWrite>) {
        for write in writes {
            match rows_of(write) {
                Ok(rows) => {
                    for (key, mut write) in rows {
                        // An account-state write that carries no ordinal, a superseded verdict's, keeps the ordinal of
                        // the write it replaces, so the writer's acknowledgment still names the entry that write's
                        // mark stamped and a load that reads the row past it drops that entry.
                        if let StateWrite::AccountState { marked_ordinal, .. } = &mut write {
                            if marked_ordinal.is_none() {
                                if let Some(StateWrite::AccountState {
                                    marked_ordinal: held,
                                    ..
                                }) = self.open.get(&key)
                                {
                                    *marked_ordinal = *held;
                                }
                            }
                        }
                        self.open.insert(key, write);
                    }
                }
                Err(rekey) => {
                    let rows = std::mem::take(&mut self.open);
                    self.closed.push((rows, *rekey));
                }
            }
        }
    }

    /// The backlog as one batch in its order: each segment's rows, then the rekey that closed it.
    fn take(&mut self) -> Vec<StateWrite> {
        let Deferred { closed, open } = std::mem::take(self);
        let mut batch = Vec::new();
        for (rows, rekey) in closed {
            batch.extend(rows.into_values());
            batch.push(StateWrite::Rekey(rekey));
        }
        batch.extend(open.into_values());
        batch
    }
}

/// The rows a write lands on, each with the write that lands there: an affinity batch splits into one write per
/// key. A rekey comes back as `Err`, since it keeps its place in order rather than a row's. No wildcard, so a new
/// write fails to compile until it is placed.
fn rows_of(write: StateWrite) -> Result<Vec<(DeferredKey, StateWrite)>, Box<RekeyWrite>> {
    let one = |key: DeferredKey, write: StateWrite| Ok(vec![(key, write)]);
    let affinity = |model: &str, hash: &str| DeferredKey::Affinity {
        model: model.to_string(),
        hash: hash.to_string(),
    };
    match write {
        StateWrite::AccountState {
            ref account_id,
            generations,
            ..
        } => one(
            DeferredKey::AccountState {
                account_id: account_id.clone(),
                generations,
            },
            write,
        ),
        StateWrite::DeleteAffinity(keys) => Ok(keys
            .into_iter()
            .map(|(model, hash)| {
                (
                    affinity(&model, &hash),
                    StateWrite::DeleteAffinity(vec![(model, hash)]),
                )
            })
            .collect()),
        StateWrite::DeleteCooldown(ref account_id, ref scope) => one(
            DeferredKey::Cooldown {
                account_id: account_id.clone(),
                scope: scope.clone(),
            },
            write,
        ),
        StateWrite::DeleteLapsedAgent(ref key) => one(DeferredKey::LapsedAgent(key.clone()), write),
        StateWrite::DeletePin(ref key) => one(DeferredKey::Pin(key.clone()), write),
        StateWrite::DeleteWindow {
            ref account_id,
            ref window,
            ..
        } => one(
            DeferredKey::Window {
                account_id: account_id.clone(),
                window: window.clone(),
            },
            write,
        ),
        StateWrite::PurgeModelWeekHours { .. } => one(DeferredKey::PurgeModelWeekHours, write),
        StateWrite::PurgeShedRounds { .. } => one(DeferredKey::PurgeShedRounds, write),
        StateWrite::PurgeStaleWindows => one(DeferredKey::PurgeStaleWindows, write),
        StateWrite::Rekey(rekey) => Err(Box::new(rekey)),
        StateWrite::ReplaceThinkingBinding(ref row) => one(
            DeferredKey::ThinkingBinding {
                model: row.model.clone(),
                account_a: row.account_a.clone(),
                account_b: row.account_b.clone(),
            },
            write,
        ),
        StateWrite::SetOrganization { ref account_id, .. } => {
            one(DeferredKey::Organization(account_id.clone()), write)
        }
        StateWrite::ShedRound {
            ref pool_id,
            ref account_id,
            ..
        } => one(
            DeferredKey::ShedRound {
                pool_id: pool_id.clone(),
                account_id: account_id.clone(),
            },
            write,
        ),
        StateWrite::UpsertAffinity(rows) => Ok(rows
            .into_iter()
            .map(|row| {
                (
                    affinity(&row.model, &row.hash),
                    StateWrite::UpsertAffinity(vec![row]),
                )
            })
            .collect()),
        StateWrite::UpsertCooldown(ref row) => one(
            DeferredKey::Cooldown {
                account_id: row.account_id.clone(),
                scope: row.scope.clone(),
            },
            write,
        ),
        StateWrite::UpsertCredits(ref row) => {
            one(DeferredKey::Credits(row.account_id.clone()), write)
        }
        StateWrite::UpsertLapsedAgent(ref row) => one(DeferredKey::LapsedAgent(row.key()), write),
        StateWrite::UpsertModelWeekHour(ref row) => one(
            DeferredKey::ModelWeekHour {
                account_id: row.account_id.clone(),
                window: row.window.clone(),
                hour: row.hour,
            },
            write,
        ),
        StateWrite::UpsertOverage(ref row) => {
            one(DeferredKey::Overage(row.account_id.clone()), write)
        }
        StateWrite::UpsertPin(ref row) => one(DeferredKey::Pin(row.key()), write),
        StateWrite::UpsertWindow(ref row) => one(
            DeferredKey::Window {
                account_id: row.account_id.clone(),
                window: row.window.clone(),
            },
            write,
        ),
        StateWrite::UpsertWindowSet(ref row) => one(
            DeferredKey::WindowSet {
                account_id: row.account_id.clone(),
            },
            write,
        ),
    }
}

/// The candidates the current registry gives a request admitted under an earlier one, or the refusal it answers.
fn rederived(
    snapshot: &RegistrySnapshot,
    request: &SelectRequest,
    now: i64,
) -> Result<Vec<Candidate>, Refusal> {
    let key = snapshot
        .authenticate_id(&request.key_id, request.key_generation, now)
        .map_err(Refusal::Key)?;
    resolve(
        snapshot,
        key,
        &request.canonical_model,
        &request.folded_model,
    )
    .map_err(Refusal::Resolve)
}

/// The snapshot's account under the id while it is still the holder a report was formed about, `None` once the
/// account is gone or was deleted and created again, which resets both generations to the values the old holder
/// started at.
fn holder<'a>(
    snapshot: &'a RegistrySnapshot,
    account_id: &str,
    incarnation: u64,
) -> Option<&'a phoebis_store::AccountRow> {
    let account = snapshot.holder(account_id, incarnation);
    if account.is_none() {
        tracing::debug!(account = %account_id, "a report named a holder the id has moved past");
    }
    account
}

fn current(shared: &RwLock<Arc<RegistrySnapshot>>) -> Arc<RegistrySnapshot> {
    shared.read().expect("snapshot lock poisoned").clone()
}

/// The pool a pin event outside a selection names: the one the snapshot holds for the key, `None` for a key it no
/// longer holds.
fn key_pool_id(snapshot: &RegistrySnapshot, key_id: &str) -> Option<String> {
    snapshot.key_pool(key_id).map(|pool| pool.id.clone())
}

/// The burn window of the pool the key routes through, or the default preset's for a key the snapshot no longer
/// holds, whose pin the next purge drops anyway.
fn burn_window_ms(snapshot: &RegistrySnapshot, key_id: &str) -> i64 {
    snapshot
        .key_pool(key_id)
        .map_or_else(default_burn_average_ms, burn_average_ms)
}

/// The poll's extra-usage state, its utilization a fraction as the windows read; `None` when the snapshot carries
/// none. `incarnation` is the holder of the account id the snapshot was fetched for.
pub fn credits_from_usage(snapshot: &UsageSnapshot, incarnation: u64) -> Option<CreditsState> {
    snapshot.extra_usage.as_ref().map(|e| CreditsState {
        enabled: e.is_enabled,
        disabled_reason: e.disabled_reason.clone(),
        utilization: e.utilization.map(|u| u / 100.0),
        observed_at: snapshot.fetched_at,
        incarnation,
    })
}

/// `incarnation` is the holder of the account id the snapshot was fetched for, which the evidence names. The
/// sample keeps `five_hour`, `seven_day` and every other `seven_day_*` window under the endpoint's key, and the
/// `limits` window as `seven_day_fable`; a key no family row names is kept and feeds no allowance.
pub fn sample_from_usage(
    snapshot: &UsageSnapshot,
    incarnation: u64,
) -> (UtilizationSample, Option<OverageEvidence>) {
    let mut sample = UtilizationSample {
        observed_at: snapshot.fetched_at,
        poll: true,
        ..Default::default()
    };
    let kept = snapshot
        .windows
        .iter()
        .filter(|w| is_plan_window(&w.key))
        .map(|w| (w.key.as_str(), w));
    // The `limits` window comes last, so it is the Fable week's reading whatever top-level key the endpoint sends.
    let fable = snapshot.fable_window.iter().map(|w| (SEVEN_DAY_FABLE, w));
    for (name, window) in kept.chain(fable) {
        if let Some(utilization) = window.utilization {
            sample = sample.with(
                name,
                WindowReading {
                    utilization: utilization / 100.0,
                    reset: window.resets_at,
                    observed_at: snapshot.fetched_at,
                    source: WindowSource::Poll,
                    plan: None,
                    tier: None,
                },
            );
        }
    }
    let read = [FIVE_HOUR, SEVEN_DAY]
        .map(|name| sample.windows.get(name).map(|r| (r.utilization, r.reset)));
    let overage = read.iter().any(Option::is_some).then(|| OverageEvidence {
        in_use: snapshot.extra_usage.as_ref().is_some_and(|e| e.is_enabled)
            && read
                .iter()
                .flatten()
                .any(|&(utilization, _)| utilization >= 1.0),
        since: None,
        reset: latest_full_reset(
            read.iter()
                .flatten()
                .map(|&(utilization, reset)| (Some(utilization), reset)),
        ),
        observed_at: snapshot.fetched_at,
        source: EvidenceSource::Sample,
        incarnation,
    });
    (sample, overage)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use phoebis_store::{AccountKind, AccountRow, ResolutionRow, StorageKey, WindowRow};

    use super::*;
    use crate::select::FIVE_HOUR_MS;

    /// The wall clock, for a case that reads no stamp.
    fn wall() -> Clock {
        Arc::new(|| jiff::Timestamp::now().as_millisecond())
    }

    fn cooldown(account_id: &str, scope: &str) -> CooldownRow {
        CooldownRow {
            account_id: account_id.into(),
            scope: CooldownScope::parse(scope).unwrap(),
            until: 10_000,
            set_at: 0,
            reason: "rate_limit".into(),
            window: "five_hour".into(),
            source_request_id: None,
            incarnation: 1,
            spend_share: None,
        }
    }

    /// A rekey whose moved cooldown names an account the store does not hold, which
    /// `cooldowns.account_id REFERENCES accounts(id)` refuses.
    fn refused_rekey(spelling: &str, dated_id: &str) -> StateWrite {
        StateWrite::Rekey(RekeyWrite {
            resolution: ResolutionRow {
                spelling: spelling.into(),
                dated_id: dated_id.into(),
                resolved_at: 1_000,
            },
            delete_pins: Vec::new(),
            upsert_pins: Vec::new(),
            delete_cooldowns: Vec::new(),
            upsert_cooldowns: vec![cooldown("ghost", &format!("model:{dated_id}"))],
            delete_bindings: Vec::new(),
            upsert_bindings: Vec::new(),
            delete_lapsed_agents: Vec::new(),
            upsert_lapsed_agents: Vec::new(),
        })
    }

    /// A handle over a mailbox whose receiver the test holds, built as `spawn` builds one.
    fn handle_over(tx: tokio::sync::mpsc::Sender<Command>) -> RouterHandle {
        RouterHandle {
            actions: broadcast::channel(1).0,
            affinity: Arc::default(),
            dropped: Arc::default(),
            dropped_refusals: Arc::default(),
            events: broadcast::channel(1).0,
            in_flight: InFlight::default(),
            load_counts: LoadCounts::default(),
            pending: Pending::default(),
            reports: Arc::default(),
            restarts: broadcast::channel(1).0,
            snapshot: Arc::new(RwLock::new(Arc::new(RegistrySnapshot::from_load(
                RegistryLoad::default(),
                [0; 32],
                0,
                1,
            )))),
            tx,
            writer: Arc::default(),
        }
    }

    fn dropped(handle: &RouterHandle) -> u64 {
        handle.dropped_reports().iter().map(|(_, n)| n).sum()
    }

    fn pin_row(model: &str) -> PinRow {
        PinRow {
            key_id: "k".into(),
            session_id: "s".into(),
            agent_id: "main".into(),
            model: model.into(),
            account_id: "a".into(),
            epoch: 1,
            created_at: 0,
            last_used_at: 0,
            key_generation: 0,
            incarnation: 1,
            burn: PinBurn::default(),
            burn_at: None,
            burn_banded: PinBurn::default(),
            burn_fast: PinBurn::default(),
            burn_unmetered: PinBurn::default(),
            burn_unmetered_model: None,
            last_input_tokens: 0,
            last_refresh_at: 0,
            cache_ttl_ms: 300_000,
            shed: None,
            static_hash: None,
            tail_hash: None,
            lane: crate::lane_key(model, "standard", "none", "-"),
            entrypoint: None,
            mark: None,
            auxiliary_only: false,
            effort: None,
            ended: false,
            thinking_sums: Default::default(),
            bind: None,
            compacted: false,
            parent_agent_id: None,
            marker: true,
            keepalive_stopped: false,
        }
    }

    #[test]
    fn regime_rates_answer_the_regimes_table_for_a_listed_entrypoint_and_the_base_otherwise() {
        let desk = RateTable {
            fallback: crate::state::Rates::flat(0.5),
            ..RateTable::unit()
        };
        let rates = RegimeRates {
            base: RateTable::unit(),
            regimes: HashMap::from([("desk".to_string(), desk.clone())]),
            entrypoints: HashMap::from([
                ("desk".to_string(), "desk".to_string()),
                ("pane".to_string(), "desk".to_string()),
            ]),
        };
        assert_eq!(rates.for_entrypoint(Some("desk")), &desk);
        assert_eq!(
            rates.for_entrypoint(Some("pane")),
            &desk,
            "every entrypoint the regime lists reads its table"
        );
        assert_eq!(
            rates.for_entrypoint(None),
            &RateTable::unit(),
            "no entrypoint is the base regime"
        );
        assert_eq!(
            rates.for_entrypoint(Some("sdk-cli")),
            &RateTable::unit(),
            "an entrypoint no regime lists prices at the base"
        );
        assert_eq!(
            RegimeRates::unit().for_entrypoint(Some("desk")),
            &RateTable::unit(),
            "the unit tables list no regime"
        );
    }

    #[test]
    fn a_pins_price_adds_its_rows_fast_usage_under_usd() {
        let flat = |rate: f64| RateTable {
            fallback: crate::state::Rates::flat(rate),
            ..RateTable::unit()
        };
        let rates = BurnRates {
            dollars: flat(0.25),
            five_hour: RegimeRates {
                base: flat(0.125),
                ..RegimeRates::unit()
            },
            seven_day: RegimeRates::unit(),
            fast: flat(0.5),
        };
        let input = |input: f64| PinBurn {
            input,
            ..PinBurn::default()
        };
        let pin = PinRow {
            burn: input(4.0),
            burn_banded: input(16.0),
            burn_fast: input(6.0),
            ..pin_row("m")
        };
        assert_eq!(
            rates.price_pin(BurnUnit::Usd, &pin, FIVE_HOUR),
            Some(4.0 * 0.25 + 6.0 * 0.5),
            "the row's plain copy at the dollar rate plus its fast usage at the fast rate"
        );
    }

    #[test]
    fn a_pins_classifier_copy_prices_at_the_model_it_names_under_usd() {
        // The pin's model costs five times the copy's.
        let mut dollars = RateTable::unit();
        dollars
            .rows
            .insert("pinned".into(), crate::state::Rates::flat(1.25));
        dollars
            .rows
            .insert("classifier".into(), crate::state::Rates::flat(0.25));
        let rates = BurnRates {
            dollars,
            ..BurnRates::default()
        };
        let pin = PinRow {
            burn_unmetered: PinBurn {
                input: 2.0,
                ..PinBurn::default()
            },
            burn_unmetered_model: Some("classifier".into()),
            ..pin_row("pinned")
        };
        assert_eq!(
            rates.price_pin(BurnUnit::Usd, &pin, FIVE_HOUR),
            Some(2.0 * 0.25),
            "the copy's tokens at the classifier's model's dollar rate, not the pin's"
        );
    }

    /// Both arms of an open window's bound take the reset's slack: the request that opened the window can reach the
    /// upstream after `at`, so a second reading with no reset inside the slack past `open_until` is the same window,
    /// as a reading naming a reset inside it is.
    #[test]
    fn a_reading_with_no_reset_inside_the_slack_past_the_open_windows_length_is_the_same_cycle() {
        let at = 1_000;
        let open_until = at + FIVE_HOUR_MS;
        assert!(same_cycle((None, at), None, open_until, FIVE_HOUR));
        assert!(
            same_cycle((None, at), None, open_until + RESET_SLACK_MS / 2, FIVE_HOUR),
            "inside the slack, as the named-reset arm reads it"
        );
        assert!(
            same_cycle(
                (None, at),
                Some(open_until + RESET_SLACK_MS / 2),
                open_until,
                FIVE_HOUR
            ),
            "the named-reset arm's own slack"
        );
        assert!(
            !same_cycle((None, at), None, open_until + RESET_SLACK_MS + 1, FIVE_HOUR),
            "past the slack a later window"
        );
    }

    /// A reading that names no reset over a wall announced with one is of that wall's cycle until the announced reset
    /// passes, with the slack the named-reset arm takes, and of another cycle past it.
    #[test]
    fn a_reading_with_no_reset_is_of_the_announced_resets_cycle_up_to_the_reset_and_its_slack() {
        let at = 1_000;
        let reset = at + FIVE_HOUR_MS;
        assert!(
            !same_cycle(
                (Some(reset), at),
                None,
                reset + RESET_SLACK_MS + 1,
                FIVE_HOUR
            ),
            "past the slack another cycle"
        );
        assert!(
            same_cycle((Some(reset), at), None, reset - 1_000, FIVE_HOUR),
            "before the reset the announced cycle"
        );
        assert!(same_cycle((Some(reset), at), None, reset, FIVE_HOUR));
        assert!(
            same_cycle((Some(reset), at), None, reset + RESET_SLACK_MS, FIVE_HOUR),
            "inside the slack, as the named-reset arm reads it"
        );
    }

    /// A reading taken after the shutdown closed the mailbox and before the final drain lands with that drain and
    /// counts no drop; one taken after the final drain lands nowhere and counts one.
    #[test]
    fn a_reading_between_the_mailbox_closing_and_the_final_drain_lands_and_one_after_it_counts_a_drop(
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        let handle = handle_over(tx);
        close_mailbox(&handle.pending, &mut rx);
        assert!(handle.pend(Report::Accounting { degraded: true }).is_none());
        assert_eq!(
            dropped(&handle),
            0,
            "the final drain still takes the reading"
        );
        assert_eq!(take_final(&handle.pending).len(), 1);
        assert!(handle
            .pend(Report::Accounting { degraded: false })
            .is_none());
        assert_eq!(
            dropped(&handle),
            1,
            "after the final drain nothing takes the reading"
        );
        assert!(
            handle.dropped_reports().contains(&("accounting", 1)),
            "the drop counts under the reading's kind"
        );
    }

    #[test]
    fn of_two_refused_rekeys_of_one_spelling_the_newer_is_the_one_retried() {
        let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
        let landed = replay(
            &store,
            vec![
                refused_rekey("claude-sonnet-4-5", "claude-sonnet-4-5-20250929"),
                refused_rekey("claude-sonnet-4-5", "claude-sonnet-4-5-20251001"),
            ],
        );
        assert_eq!(landed.skipped, 2);
        let carried = landed.rekey.expect("a rekey to retry");
        assert_eq!(
            carried.resolution.dated_id, "claude-sonnet-4-5-20251001",
            "the latest resolution of the spelling"
        );
    }

    /// A store at `scratch` holding account `a`, and a second store on the same file through a link, as a backup or
    /// an operator's `sqlite3` would hold it: the process lock is per directory, and SQLite resolves the link to the
    /// one file and its one WAL.
    fn linked_stores(scratch: &tempfile::TempDir) -> (Store, Store) {
        let key = StorageKey::generate();
        let path = scratch.path().join("store").join("router.sqlite");
        let store = Store::open(&path, &key, wall()).unwrap();
        store
            .insert_account(&AccountRow::for_tests("a", AccountKind::ApiKey))
            .unwrap();
        let linked = scratch.path().join("holder").join("router.sqlite");
        std::fs::create_dir_all(linked.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&path, &linked).unwrap();
        (store, Store::open(&linked, &key, wall()).unwrap())
    }

    /// Holds `holder`'s write lock on a thread until the answered sender is dropped or sent to.
    fn hold_the_lock(holder: Store) -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (locked, held) = mpsc::channel();
        let (release, released) = mpsc::channel::<()>();
        let holding = std::thread::spawn(move || {
            holder
                .write_routing(|_| {
                    locked.send(()).unwrap();
                    let _ = released.recv();
                    Ok(())
                })
                .unwrap();
        });
        held.recv().unwrap();
        (release, holding)
    }

    #[tokio::test]
    async fn a_database_wide_failure_counts_a_failed_batch_and_lands_its_remainder_at_the_next_wake(
    ) {
        let scratch = tempfile::tempdir().unwrap();
        let (store, holder) = linked_stores(&scratch);
        store
            .debug_set_busy_timeout(Duration::from_millis(100))
            .unwrap();
        let store = Arc::new(store);
        let figures = Arc::new(WriterShared::default());
        let mut writer = Writer {
            store: store.clone(),
            figures: figures.clone(),
            rekey: None,
            remainder: None,
        };
        let (release, holding) = hold_the_lock(holder);
        // Waits out the busy timeout twice: the wake's transaction, then the replay's first write.
        writer
            .wake(
                ["model:claude-haiku-4-5", "model:claude-opus-5"]
                    .map(|scope| StateWrite::UpsertCooldown(cooldown("a", scope)))
                    .into(),
            )
            .await;
        release.send(()).unwrap();
        holding.join().unwrap();
        assert_eq!(figures.failed_batches.load(Ordering::Relaxed), 1);
        assert!(store.load_routing().unwrap().cooldowns.is_empty());

        writer
            .wake(vec![StateWrite::UpsertCooldown(cooldown(
                "a",
                "model:claude-sonnet-5",
            ))])
            .await;
        let mut scopes: Vec<String> = store
            .load_routing()
            .unwrap()
            .cooldowns
            .into_iter()
            .map(|row| row.scope.to_string())
            .collect();
        scopes.sort();
        assert_eq!(
            scopes,
            [
                "model:claude-haiku-4-5",
                "model:claude-opus-5",
                "model:claude-sonnet-5"
            ],
            "the remainder is tried once more at the next wake, ahead of that wake's own writes"
        );
        assert_eq!(figures.failed_batches.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_lock_held_past_the_busy_timeout_stops_the_replay_at_its_first_write() {
        let scratch = tempfile::tempdir().unwrap();
        let (store, holder) = linked_stores(&scratch);
        store
            .debug_set_busy_timeout(Duration::from_millis(100))
            .unwrap();
        let (release, holding) = hold_the_lock(holder);

        let landed = replay(
            &store,
            [
                "model:claude-haiku-4-5",
                "model:claude-opus-5",
                "model:claude-sonnet-5",
            ]
            .map(|scope| StateWrite::UpsertCooldown(cooldown("a", scope)))
            .into(),
        );
        release.send(()).unwrap();
        holding.join().unwrap();

        assert_eq!(
            (landed.skipped, landed.left),
            (0, 3),
            "the first write's busy answer gave up the wake rather than waiting it out once per write"
        );
        assert_eq!(
            landed.remainder.len(),
            3,
            "the unapplied writes go back to the writer whole"
        );
        assert!(landed.stopped.expect("the busy store").is_database_wide());
        assert!(landed.refused.is_none());
        assert!(store.load_routing().unwrap().cooldowns.is_empty());
    }

    #[tokio::test]
    async fn the_handle_counts_the_windows_by_account_as_the_load_carried_them() {
        let store = Arc::new(Store::open_in_memory(&StorageKey::generate(), wall()).unwrap());
        for id in ["a", "b"] {
            store
                .insert_account(&AccountRow::for_tests(id, AccountKind::Oauth))
                .unwrap();
        }
        // Two windows of `a` and none of `b`: one account with a reading.
        for window in [FIVE_HOUR, SEVEN_DAY] {
            assert!(store
                .upsert_window(&WindowRow {
                    account_id: "a".into(),
                    incarnation: 1,
                    observed_at: 500,
                    plan: None,
                    reset: Some(10_000),
                    tier: None,
                    utilization: 0.5,
                    window: window.into(),
                })
                .unwrap());
        }
        let handle = spawn(store, Arc::new(|| 1_000), RouterConfig::default()).unwrap();
        assert_eq!(
            handle.load_counts(),
            LoadCounts {
                pins: 0,
                windows: 1,
                affinity_entries: 0,
                shed_marks: 0,
                shed_rounds_stale: 0,
            }
        );
    }

    #[test]
    fn the_projections_answer_each_windows_projection_and_demand_as_two_projection_of_reads_do() {
        use phoebis_store::{
            ApiKeyRow, CompanionPermissions, KeyFeatureAccounts, PoolMember, SubscriptionTerm,
        };

        use crate::select::{Banded, SlowDownRead};
        use crate::state::BandSegment;

        const HOUR: i64 = 3_600_000;
        const T: i64 = 10 * HOUR;
        let tier = "default_claude_max_20x";
        let mut pool = PoolRow::for_tests("p");
        pool.slow_down.slow_down = true;
        let snapshot = RegistrySnapshot::from_load(
            RegistryLoad {
                accounts: vec![AccountRow::for_tests("a", AccountKind::Oauth)],
                keys: vec![ApiKeyRow {
                    id: "k".into(),
                    label: "k".into(),
                    notes: None,
                    pool_id: "p".into(),
                    enabled: true,
                    revoked_at: None,
                    expires_at: None,
                    model_rules: Vec::new(),
                    model_rules_mode: Default::default(),
                    long_context_twins: false,
                    companion_permissions: CompanionPermissions::default(),
                    body_capture_hours: None,
                    secret_digest: Vec::new(),
                    prefix: "k".into(),
                    incarnation: 1,
                    created_at: 0,
                    updated_at: 0,
                    rotated_at: None,
                    last_used_at: None,
                    retired_secret_last_used_at: None,
                    feature_accounts: KeyFeatureAccounts::default(),
                }],
                members: vec![PoolMember {
                    pool_id: "p".into(),
                    account_id: "a".into(),
                    priority: 0,
                    budget_daily_usd: None,
                    budget_monthly_usd: None,
                }],
                pools: vec![pool],
                terms: vec![SubscriptionTerm {
                    account_id: "a".into(),
                    tier: Some(tier.into()),
                    plan: Some("max_20x".into()),
                    ..SubscriptionTerm::default()
                }],
                ..RegistryLoad::default()
            },
            [0; 32],
            0,
            1,
        );
        let pool = snapshot.pool("p").expect("the case's pool");
        let model = "claude-sonnet-5";
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![PinRow {
                session_id: "s1".into(),
                last_used_at: T,
                burn: PinBurn {
                    input: 1.0,
                    ..PinBurn::default()
                },
                burn_at: Some(T),
                last_refresh_at: T,
                ..pin_row(model)
            }],
            ..RoutingLoad::default()
        });
        // The case's own rates and band: the 5-hour window weighs twice inside the band, so its projection reads the
        // band's segments and not one flat rate.
        let (band_from, band_to) = (T + HOUR / 2, T + 3 * HOUR);
        state.set_share(
            SharePricer::default()
                .with_rate(|window, _, _, _, _, _| {
                    Some(if window == FIVE_HOUR { 1e-5 } else { 2e-6 })
                })
                .with_band_segments(move |window, _, from, to| {
                    if window != FIVE_HOUR {
                        return vec![BandSegment {
                            from,
                            to,
                            weight: 1.0,
                        }];
                    }
                    let mut edges = vec![from];
                    edges.extend(
                        [band_from, band_to]
                            .into_iter()
                            .filter(|edge| from < *edge && *edge < to),
                    );
                    edges.push(to);
                    edges
                        .windows(2)
                        .map(|pair| BandSegment {
                            from: pair[0],
                            to: pair[1],
                            weight: if band_from <= pair[0] && pair[0] < band_to {
                                2.0
                            } else {
                                1.0
                            },
                        })
                        .collect()
                }),
        );
        let reading = |utilization: f64, reset: i64| WindowReading {
            utilization,
            reset: Some(reset),
            observed_at: T,
            source: WindowSource::Head,
            plan: None,
            tier: None,
        };
        state.record_sample(
            "a",
            UtilizationSample {
                observed_at: T,
                ..Default::default()
            }
            .with(FIVE_HOUR, reading(0.4, T + 2 * HOUR))
            .with(SEVEN_DAY, reading(0.3, T + 72 * HOUR)),
            T,
        );
        // An entry in force at a realized speed of a half, so the demand reads the pin's burn at twice the achieved.
        state.write_slow_down(
            "p",
            "a",
            &SlowDownRead {
                utilization: 0.4,
                horizon: T + 2 * HOUR,
                reset: Some(T + 2 * HOUR),
                demand: 0.0,
                banded: Banded::default(),
                stretch_ms: 0,
                threshold_ms: 0,
                factor: 0.8,
                ramp: 1.0,
                ramped: 0.8,
                speed: 1.0,
                plan: Vec::new(),
                realized: 0.5,
            },
            0.5,
            T,
            HOUR,
        );
        assert_eq!(state.slow_down_speed(pool, "a", T), 0.5);

        let answer = projections(&state, &snapshot, "p", T, 60_000);
        let [account] = &answer[..] else {
            panic!("one member answers: {answer:?}");
        };
        assert_eq!(
            account
                .windows
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [FIVE_HOUR, SEVEN_DAY],
            "the windows the account holds a reading of"
        );
        for (window, answered) in &account.windows {
            let read = |burn| {
                projection_of(&state, &snapshot, pool, "a", tier, window, T, burn)
                    .expect("a window with a reading projects")
            };
            let (projection, demand) = (read(BurnRead::Achieved), read(BurnRead::Demand));
            assert_eq!(
                (
                    answered.predicted,
                    answered.projection,
                    answered.horizon,
                    answered.burn,
                    answered.demand,
                ),
                (
                    projection.predicted,
                    projection.at_horizon,
                    projection.horizon,
                    projection.burn * 3_600.0,
                    demand.burn * 3_600.0,
                ),
                "{window}: one answer carries the projection and the demand to the bit"
            );
            assert!(
                answered.demand > answered.burn,
                "{window}: the demand divides the burn by the speed: {answered:?}"
            );
        }
    }
}
