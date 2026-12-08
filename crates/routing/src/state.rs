//! What the router task owns between selections: pins, cooldowns, the newest overage evidence per account, the
//! newest utilization sample per account with the router's own charges since it, and the in-flight counts per key
//! and per account. Every mutation reports whether it changed anything so the task knows what to write through.

use std::borrow::Cow;
use std::collections::{hash_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

pub use phoebis_oauth::SEVEN_DAY_FABLE;
pub use phoebis_store::EvidenceSource;

use phoebis_store::{
    AccountKind, AccountState, AffinityRow, BindingReason, BudgetPeriod, CooldownRow,
    CooldownScope, CreditsRow, LapsedAgentRow, MarkSource, ModelWeekHourRow, OverageRow, PinBurn,
    PinKey, PinMark, PinRow, PoolMember, PoolRow, RekeyWrite, ResolutionRow, RoutingLoad,
    StateCause, Strategy, ThinkingBindingRow, WindowRow, WindowSetRow,
};
use tokio::sync::Notify;
use tokio::time::Instant;

use crate::affinity::{AffinityMap, PurgedEntry};
use crate::listing::{row_for, snapshot_date};
use crate::select::{
    affinity_ttl_ms, lane_with_model, resolved, seconds_ms, Banded, SlowDownRead,
    RATE_LIMIT_REASON, RETRY_AFTER_WINDOW, SLOW_DOWN_WAIT_MS,
};
use crate::task::{account_reason, BurnRates, LastRequest};
use crate::windows::{model_week, window_for, MODEL_WINDOWS};
use crate::RegistrySnapshot;

/// How long an api_key bucket read without its reset header stands: the buckets refill within a minute, so a
/// bucket older than that says nothing about the account now.
pub const BUCKET_LIFE_MS: i64 = 60_000;
/// A bucket refills within a minute; ten minutes keeps a live model's last reading through a quiet spell and lets
/// a model nobody asks for leave the map.
pub const BUCKET_TTL_MS: i64 = 600_000;
/// Bucket windows an account holds at most, the oldest reading evicted at insert.
pub const MAX_BUCKETS_PER_ACCOUNT: usize = 64;
pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 24 * HOUR_MS;
pub const WEEK_MS: i64 = 7 * DAY_MS;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PinRef {
    pub key_id: String,
    pub session_id: String,
    pub agent_id: String,
    pub model: String,
    pub epoch: u64,
    /// The lane the pin held once the selection that handed this out placed or renewed it. A renewal keeps the
    /// epoch across a lane change, so a report whose effect is bound to a lane checks this as well.
    pub lane: String,
    /// The pin's entrypoint as the selection stamped it, `None` for none: a client renewal writes it back to the row.
    pub entrypoint: Option<String>,
    /// The pin's effort as the selection that handed this out left it on the row, `None` for none: a client renewal
    /// writes it back to the row beside `entrypoint`.
    pub effort: Option<String>,
    /// The pin's stamp count as the selection that handed this out raised it when it wrote the pin's refresh stamp: a
    /// placement, a refreshing turn and a cold turn raise one, and a request that leaves the pin alone hands out none.
    /// The renewal stores the request's cache lifetime only while the pin's count still equals it.
    pub stamp: Option<u64>,
}

impl PinRef {
    pub fn key(&self) -> PinKey {
        PinKey::new(&self.key_id, &self.session_id, &self.agent_id, &self.model)
    }
}

/// The latest reset among the windows whose utilization reads full, each window given as its utilization and its
/// reset: under `never` an account stays out until every full window has reset, not until the first one has.
pub fn latest_full_reset(
    windows: impl IntoIterator<Item = (Option<f64>, Option<i64>)>,
) -> Option<i64> {
    windows
        .into_iter()
        .filter(|(utilization, _)| utilization.is_some_and(|u| u >= 1.0))
        .filter_map(|(_, reset)| reset)
        .max()
}

/// Where a window's reading came from: a response head, the usage poll, the registry at start (which keeps no
/// origin), or the router's own prediction once a charge or a passed reset moved the stored reading.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSource {
    Head,
    Poll,
    Predicted,
    Stored,
}

impl WindowSource {
    pub fn as_str(self) -> &'static str {
        match self {
            WindowSource::Head => "head",
            WindowSource::Poll => "poll",
            WindowSource::Predicted => "predicted",
            WindowSource::Stored => "stored",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OverageEvidence {
    pub in_use: bool,
    pub since: Option<i64>,
    pub reset: Option<i64>,
    pub observed_at: i64,
    pub source: EvidenceSource,
    /// The holder of the account id the reading is about.
    pub incarnation: u64,
}

impl OverageEvidence {
    /// The one overage predicate: the flag stands while the reset the evidence names is ahead of `now`, or,
    /// when it names none, for `fallback_ms` past the observation. Every reader, the keepalive's included,
    /// applies this so the probe gate and the selector never disagree about the same evidence.
    pub fn stands(&self, now: i64, fallback_ms: i64) -> bool {
        if !self.in_use {
            return false;
        }
        match self.reset {
            Some(reset) => reset > now,
            None => now - self.observed_at < fallback_ms,
        }
    }
}

/// The poll's newest extra-usage state of an account, for the fast eligibility; the registry keeps the newest one
/// per holder, so a restart judges on it until the next poll lands.
#[derive(Clone, Debug, PartialEq)]
pub struct CreditsState {
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    /// A fraction of the monthly limit, as the plan windows read.
    pub utilization: Option<f64>,
    pub observed_at: i64,
    pub incarnation: u64,
}

impl CreditsState {
    /// The reason fast mode cannot draw credits here, for a reading as it arrives: `blocked_with_share` over the
    /// reading's own share.
    pub fn blocked(&self) -> Option<&str> {
        self.blocked_with_share(self.utilization)
    }

    /// The reason fast mode cannot draw credits here with `share` standing for the reading's: the poll's own reason,
    /// `extra_usage_disabled` for a disabled state without one, `org_spend_cap_reached` at a share of one or more, and
    /// `None` while credits have room.
    pub fn blocked_with_share(&self, share: Option<f64>) -> Option<&str> {
        if let Some(reason) = self.disabled_reason.as_deref().filter(|r| !r.is_empty()) {
            return Some(reason);
        }
        if !self.enabled {
            return Some("extra_usage_disabled");
        }
        share
            .is_some_and(|u| u >= 1.0)
            .then_some("org_spend_cap_reached")
    }
}

/// 00:00:00 UTC on the first of the calendar month after the UTC month of `now`, in epoch milliseconds: the spend
/// window's reset while no head has named one.
pub fn spend_reset_estimate(now: i64) -> i64 {
    let utc = jiff::tz::TimeZone::UTC;
    // An instant outside the calendar's range has no month to roll, so it answers itself.
    jiff::Timestamp::from_millisecond(now)
        .ok()
        .and_then(|instant| {
            instant
                .to_zoned(utc.clone())
                .date()
                .first_of_month()
                .checked_add(jiff::Span::new().months(1))
                .ok()
        })
        .and_then(|first| first.to_zoned(utc).ok())
        .map_or(now, |midnight| midnight.timestamp().as_millisecond())
}

/// The reset a spend reading was taken under: the reset its head named where that is ahead of the reading's
/// instant, else the estimate over that instant. The router and the account view both read a share's expiry
/// through this, so the hold and the meter lapse at one instant.
pub fn spend_reading_reset(observed_at: i64, head_reset: Option<i64>) -> i64 {
    head_reset
        .filter(|reset| *reset > observed_at)
        .unwrap_or_else(|| spend_reset_estimate(observed_at))
}

/// Where a spend window's reset came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SpendResetSource {
    Estimated,
    Head,
}

impl SpendResetSource {
    /// The word the serialization writes.
    pub fn as_str(self) -> &'static str {
        match self {
            SpendResetSource::Estimated => "estimated",
            SpendResetSource::Head => "head",
        }
    }
}

/// A usage-based account's spend window as the selector and the views read it.
#[derive(Clone, Debug, PartialEq)]
pub struct SpendWindow {
    /// The share, the newest of the poll's and a head's: `None` until one arrived, and once the reset it was read
    /// under has passed with no newer reading, as a spent plan window's reading lapses at its reset.
    pub utilization: Option<f64>,
    /// `poll` or `head` for a reading of this run, `None` for the persisted share a restart reads, whose row keeps
    /// no source.
    pub share_source: Option<&'static str>,
    pub reset: i64,
    pub reset_source: SpendResetSource,
    /// The newest reading's instant, `None` until one arrived.
    pub observed_at: Option<i64>,
}

/// The reading that set a usage-based account's share in this run, kept beside the credits state it set.
#[derive(Clone, Copy, Debug)]
struct SpendShare {
    source: &'static str,
    /// `spend_reading_reset` of the reading, where the share lapses.
    reset: i64,
    observed_at: i64,
}

pub const FIVE_HOUR: &str = "five_hour";
pub const SEVEN_DAY: &str = "seven_day";

/// `five_hour`, `seven_day`, or a `seven_day_` claim: the plan windows the classifier names on a cooldown row.
pub fn is_plan_window(window: &str) -> bool {
    window == FIVE_HOUR || is_weekly_window(window)
}

/// `seven_day` or a `seven_day_` claim: the plan windows that span a week.
pub fn is_weekly_window(window: &str) -> bool {
    window == SEVEN_DAY || window.starts_with("seven_day_")
}

/// The plan windows a model's requests draw: both shared windows, and the model's own week where it has one.
pub fn plan_windows(canonical_model: &str) -> impl Iterator<Item = &'static str> {
    [FIVE_HOUR, SEVEN_DAY]
        .into_iter()
        .chain(model_week(canonical_model))
}

/// Every plan window an account can hold a reading of, in the trigger's order: both shared windows, then each model
/// week `MODEL_WINDOWS` names. The projections, the member facts, the projected windows of every answer that asks the
/// router for a pool's projections and the hours of `GET /admin/analytics/accounts` iterate this one list, so a week
/// added to the table is read wherever the others are.
pub fn all_plan_windows() -> impl Iterator<Item = &'static str> {
    [FIVE_HOUR, SEVEN_DAY]
        .into_iter()
        .chain(MODEL_WINDOWS.iter().map(|(_, window)| *window))
}

/// The one fast-eligibility rule over a live cooldown row, which the selector's walk (through `blocking_cooldown`)
/// and the keepalive's gate both call: whether the row keeps a request of this speed for `canonical_model` off its
/// account. An `account` row holds either speed unless the request is fast and the row's window is a plan window,
/// since a fast request draws usage credits and no plan window; the model's `model:` row holds either speed; the
/// fast lane's two rows, `fast` (its rate limit) and `fast_credits` (its usage-credits refusal), hold a fast request
/// alone. For the same reason no overage hold applies to a fast request, a rule both callers apply beside this one.
pub fn cooldown_holds(
    scope: &CooldownScope,
    window: &str,
    canonical_model: &str,
    fast: bool,
) -> bool {
    match scope {
        CooldownScope::Account => !(fast && is_plan_window(window)),
        CooldownScope::Fast | CooldownScope::FastCredits => fast,
        CooldownScope::Model(model) => model == canonical_model,
    }
}

/// One window's reading: utilization as a fraction, the reset that refunds it when the source named one, and
/// when it was read; a reading is replaced only by a newer one for the same window.
#[derive(Clone, Debug, PartialEq)]
pub struct WindowReading {
    pub utilization: f64,
    pub reset: Option<i64>,
    pub observed_at: i64,
    pub source: WindowSource,
    /// The account's resolved plan word and stored rate-limit tier at the instant the reading was taken, which a
    /// reset's event and the allowance route answer. None on a reading loaded from a row written before the pair.
    pub plan: Option<String>,
    pub tier: Option<String>,
}

/// The width a head's figure is cut to: a head names the whole percent its window stands in.
pub const HEAD_PERCENT: f64 = 0.01;

/// The fast lane's two buckets, per organization and shared by every fast-capable model, so the names carry no
/// model suffix and neither `worst_bucket`'s prefixes nor the plan-window persistence match them.
pub const FAST_INPUT: &str = "fast_input";
pub const FAST_OUTPUT: &str = "fast_output";

/// The prefix of an api_key account's input-token bucket, named `itpm:<canonical model>` per model.
pub const INPUT_TOKENS_BUCKET: &str = "itpm";
/// The prefix of an api_key account's output-token bucket, named `otpm:<canonical model>` per model.
pub const OUTPUT_TOKENS_BUCKET: &str = "otpm";
/// The prefix of an api_key account's request bucket, named `rpm:<canonical model>` per model.
pub const REQUESTS_BUCKET: &str = "rpm";

/// An api_key bucket, one per canonical model under each prefix.
fn is_model_bucket(window: &str) -> bool {
    [INPUT_TOKENS_BUCKET, OUTPUT_TOKENS_BUCKET, REQUESTS_BUCKET]
        .iter()
        .any(|prefix| {
            window
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(':'))
        })
}

/// A window `BUCKET_TTL_MS` and `MAX_BUCKETS_PER_ACCOUNT` bound: an api_key bucket or one of the fast lane's two,
/// never a plan window.
fn is_bucket_window(window: &str) -> bool {
    is_model_bucket(window) || window == FAST_INPUT || window == FAST_OUTPUT
}

/// An account's latest readings by window name: `five_hour`, `seven_day`, `seven_day_fable` and any other
/// `seven_day_*` key the usage endpoint reports for a subscription account; `rpm:<model>`, `itpm:<model>`,
/// `otpm:<model>` per canonical model for an api_key account; and for either kind `FAST_INPUT` and `FAST_OUTPUT`,
/// the fast lane's two buckets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct UtilizationSample {
    pub windows: BTreeMap<String, WindowReading>,
    pub observed_at: i64,
    /// True for the sample a clean poll body built, false for a head's, which carries some windows only. A poll's
    /// sample settles the shared window set and a head's never touches it.
    pub poll: bool,
    /// The shared windows the newest clean poll carried, `None` before the first clean poll, when both are of the
    /// set. Covers `five_hour` and `seven_day` alone: a model week is read and booked whatever the set holds.
    pub polled: Option<BTreeSet<String>>,
    /// The `observed_at` of the poll that named `polled`, `None` with it: a poll older than it neither drops a
    /// window nor rewrites the set, so two polls that drain out of age order settle on the newer.
    pub polled_at: Option<i64>,
}

/// What `record_sample` did: the windows whose reading moved and, under a poll, the shared windows it dropped.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recorded {
    pub moved: Vec<String>,
    pub dropped: Vec<String>,
}

impl UtilizationSample {
    /// The reading the sample holds for `window`.
    pub fn reading(&self, window: &str) -> Option<WindowReading> {
        self.windows.get(window).cloned()
    }

    /// Whether the account has `window`: a model week always, a shared window where `polled` is unset or names it.
    pub fn has_window(&self, window: &str) -> bool {
        (window != FIVE_HOUR && window != SEVEN_DAY)
            || self
                .polled
                .as_ref()
                .is_none_or(|polled| polled.contains(window))
    }

    /// The worst api_key bucket still standing at `now`: its reset ahead, or read within `BUCKET_LIFE_MS` when it
    /// named none; `None` when every bucket was refunded or aged, which reads as untouched.
    pub fn worst_bucket(&self, now: i64) -> Option<WindowReading> {
        self.windows
            .iter()
            .filter(|(name, _)| is_model_bucket(name))
            .filter(|(_, reading)| match reading.reset {
                Some(reset) => reset > now,
                None => now - reading.observed_at < BUCKET_LIFE_MS,
            })
            .map(|(_, reading)| reading)
            .max_by(|a, b| a.utilization.total_cmp(&b.utilization))
            .cloned()
    }

    /// The sample with `reading` as its reading of `window`, in place of any it held, as `sample_from_usage` builds a
    /// poll's sample one window at a time.
    pub fn with(mut self, window: &str, reading: WindowReading) -> UtilizationSample {
        self.windows.insert(window.to_string(), reading);
        self
    }
}

// A pin write goes out on nearly every placement and moves once into the writer's batch. Boxing it would put an
// allocation on that path to shrink the rarer writes queued beside it.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq)]
pub enum StateWrite {
    /// The relay's verdict on an account, fenced by the incarnation and the generations the attempt that
    /// formed it went out with. It travels with the rest of the routing writes so shutdown drains it like any
    /// other. `cause` and `detail` are stored with the state, and both ride to the event the loop emits when the write
    /// moves the row's state.
    AccountState {
        account_id: String,
        state: AccountState,
        incarnation: u64,
        lifecycle_generation: u64,
        credential_generation: u64,
        cause: StateCause,
        detail: Option<String>,
        /// The ordinal of the funding retry the loop stamped for this mark, carried back on the writer's acknowledgment
        /// so it credits that entry alone. `None` for a mark that is not `FundingRequired` and for a superseded
        /// verdict's write, which its fences refuse.
        marked_ordinal: Option<u64>,
    },
    DeleteAffinity(Vec<(String, String)>),
    DeleteCooldown(String, CooldownScope),
    /// A lapsed agent's record that its placement took, or that the purge ended.
    DeleteLapsedAgent(PinKey),
    /// A replaced pin's removal, which a pin that leaves for good (a release, a client error, the purge's expiry)
    /// takes as well.
    DeletePin(PinKey),
    /// A shared window a clean poll dropped: its stored reading leaves, fenced by the incarnation.
    DeleteWindow {
        account_id: String,
        window: String,
        incarnation: u64,
    },
    /// `before` is `oldest_kept_hour` at the purge tick, so the stored record keeps the week the state keeps.
    PurgeModelWeekHours {
        before: i64,
    },
    /// `before` is `now` less the longest `shed_dwell_seconds` of the snapshot's pools, computed at the purge tick.
    PurgeShedRounds {
        before: i64,
    },
    /// The purge tick's sweep of window, window set and credits rows no current holder of their id wrote.
    PurgeStaleWindows,
    /// One resolution landing, committed as one transaction so the store never holds moved rows without the
    /// spelling row that finds them after a restart.
    Rekey(RekeyWrite),
    /// A pair's fact as an observation closed it, in place of the one the pair held.
    ReplaceThinkingBinding(ThinkingBindingRow),
    /// The organization that an upstream answer taught for an account with a stored identity, written into that
    /// identity, fenced by the incarnation.
    SetOrganization {
        account_id: String,
        incarnation: u64,
        organization: String,
    },
    /// A pool's shedding round on an account: the round's time, which replaces the pool's previous one on the account
    /// so the dwell survives a restart. The marks travel on the pin rows the round writes beside it.
    ShedRound {
        pool_id: String,
        account_id: String,
        incarnation: u64,
        round_at: i64,
    },
    UpsertAffinity(Vec<AffinityRow>),
    UpsertCooldown(CooldownRow),
    UpsertCredits(CreditsRow),
    /// The record that the purge wrote for a pin it took as expired, or that the release wrote for a pin whose creating
    /// request ended in a client error.
    UpsertLapsedAgent(LapsedAgentRow),
    /// One clock hour of a model week's record at the sum the state holds after a completion added to it.
    UpsertModelWeekHour(ModelWeekHourRow),
    UpsertOverage(OverageRow),
    UpsertPin(PinRow),
    UpsertWindow(WindowRow),
    /// The set a clean poll settled, written on every clean poll that settles it.
    UpsertWindowSet(WindowSetRow),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Purged {
    /// The removed entries' keys, for the store's delete.
    pub affinity: Vec<(String, String)>,
    /// The same entries whole, with why each left, for the expiry events.
    pub affinity_entries: Vec<PurgedEntry>,
    /// The lapses that reports met since the last purge, then those the same walk found, for their own expiry events.
    /// The walk marks each entry it found lapsed as fired, so a removed one in `affinity_entries` carries the mark.
    pub affinity_lapses: Vec<PurgedEntry>,
    pub cooldowns: Vec<(String, CooldownScope)>,
    /// The records this purge wrote, one for each pin it took as `expired`, where a pin last used more than
    /// `LAPSED_AGENT_MS` back writes no record.
    pub lapsed: Vec<LapsedAgentRow>,
    /// The keys of the records this purge ended, none of them a key that `lapsed` holds.
    pub lapsed_ended: Vec<PinKey>,
    /// Each dropped pin's row with the one fact that dropped it: `deleted`, `expired`, or `unserved`.
    pub pins: Vec<(PinRow, &'static str)>,
    /// The slow-down entries dropped, by pool id and account id, whole: an open span ends with its entry.
    pub slow_downs: Vec<((String, String), SlowDownState)>,
    /// Each dropped pin of a deleted account that `trace_stands` holds: the session's trace, which the next request
    /// that takes a pin lands as a move off the account.
    pub traced: Vec<PinRow>,
}

/// A member's spend in one budgeted period, as the ledger last answered it; memory only. The period it was summed
/// over travels with it: a row whose `period` the member carries no budget for, or whose bounds do not hold
/// `now`, is no obstacle.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberSpend {
    pub pool_id: String,
    pub account_id: String,
    pub period: BudgetPeriod,
    pub period_start: i64,
    pub period_end: i64,
    pub spent_usd: f64,
    pub observed_at: i64,
}

/// A candidate's sort key in `choose`: group, priority, and the overage bit under the kind order; otherwise 1 for
/// a candidate kept on extra usage with a spent window (0 for every other), priority, and the overage bit.
pub type Tier = (u8, u32, u8);

/// One usage report's token counts, the shape the relay reads off `Usage`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PinUsage {
    pub input: u64,
    pub cache_read: u64,
    pub write_5m: u64,
    pub write_1h: u64,
    pub output: u64,
}

impl PinUsage {
    /// The prompt length an attempt is priced by: its uncached input, its cache read and its two cache writes
    /// together, what the API counted as the request's input. The output, the thinking share of it and the tokens a
    /// context edit cleared are not part of it.
    pub fn prompt_tokens(&self) -> u64 {
        self.input + self.cache_read + self.write_5m + self.write_1h
    }
}

/// The blocks an answer dropped from the request under one `<type>.<reason>` key, the shape the relay reads off the
/// answer's `input_transformations`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DroppedBlocks {
    pub blocks: u64,
    /// The lowest index `i` of the dropped blocks' `messages.{i}` paths.
    pub first_message: u64,
}

/// The share of an account's own window a completed request consumed, priced through the ledger's tables, which
/// this crate cannot name; the default prices nothing, so a task spawned without one predicts from readings alone.
#[derive(Clone)]
pub struct SharePricer {
    price: Arc<Price>,
    measured: Arc<Measured>,
    rate: Arc<Rate>,
    equivalent: Arc<Equivalent>,
    band_segments: Arc<BandSegments>,
    week_factor: Arc<WeekFactor>,
    regimes: Arc<Regimes>,
}

type Price = dyn Fn(&str, Option<&str>, &str, &str, PinUsage, i64) -> Option<f64> + Send + Sync;
type Measured = dyn Fn(&str) -> bool + Send + Sync;
type Rate = dyn Fn(&str, Option<&str>, &str, &str, &PinBurn, i64) -> Option<f64> + Send + Sync;
type Equivalent = dyn Fn(&str, Option<&str>, &str, PinUsage, i64) -> Option<f64> + Send + Sync;
type BandSegments = dyn Fn(&str, Option<&str>, i64, i64) -> Vec<BandSegment> + Send + Sync;
type WeekFactor = dyn Fn(&str, i64) -> Option<f64> + Send + Sync;
type Regimes = dyn Fn(i64) -> Vec<(String, Vec<String>)> + Send + Sync;

/// One piece of a span as the band weighs it: `[from, to)` in milliseconds at `weight`, one over the regime's capacity
/// factor inside the band and 1 outside.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BandSegment {
    pub from: i64,
    pub to: i64,
    pub weight: f64,
}

impl SharePricer {
    /// `price(window, entrypoint, tier, canonical_model, usage, at)`: the share of `window` on `tier` at `at` (the
    /// band weighs the 5-hour window at a completion) under the regime `entrypoint` names, the base one for `None`,
    /// and `None` for a window the tables cannot price for the model on the tier.
    pub fn new(
        price: impl Fn(&str, Option<&str>, &str, &str, PinUsage, i64) -> Option<f64>
            + Send
            + Sync
            + 'static,
    ) -> SharePricer {
        SharePricer {
            price: Arc::new(price),
            measured: Arc::new(|_| true),
            rate: Arc::new(|_, _, _, _, _, _| None),
            equivalent: Arc::new(|_, _, _, _, _| None),
            band_segments: Arc::new(|_, _, from, to| {
                vec![BandSegment {
                    from,
                    to,
                    weight: 1.0,
                }]
            }),
            week_factor: Arc::new(|_, _| None),
            regimes: Arc::new(|_| Vec::new()),
        }
    }

    /// `measured(window)`: whether the tables name `window` rather than price it as the 7-day share once; every
    /// window reads measured until this is set.
    pub fn with_measured(
        self,
        measured: impl Fn(&str) -> bool + Send + Sync + 'static,
    ) -> SharePricer {
        SharePricer {
            measured: Arc::new(measured),
            ..self
        }
    }

    /// `rate(window, entrypoint, tier, canonical_model, burn, at)`: the share of `window` on `tier` a pin burning
    /// `burn` typed tokens a second consumes per second at the band of `at` under the regime `entrypoint` names, the
    /// base one for `None`. The rate is `None` for a model without a weight, a tier the file lacks or a window the
    /// tier has no capacity on. Every pricer prices nothing here until it is set.
    pub fn with_rate(
        self,
        rate: impl Fn(&str, Option<&str>, &str, &str, &PinBurn, i64) -> Option<f64>
            + Send
            + Sync
            + 'static,
    ) -> SharePricer {
        SharePricer {
            rate: Arc::new(rate),
            ..self
        }
    }

    /// `equivalent(window, entrypoint, canonical_model, usage, at)`: the Pro share of `window`, the share a Pro account
    /// would spend on `usage` under the regime the entrypoint names, at the band of `at`. `None` for a window the
    /// tables cannot price for the model. Every pricer prices nothing here until it is set.
    pub fn with_equivalent(
        self,
        equivalent: impl Fn(&str, Option<&str>, &str, PinUsage, i64) -> Option<f64>
            + Send
            + Sync
            + 'static,
    ) -> SharePricer {
        SharePricer {
            equivalent: Arc::new(equivalent),
            ..self
        }
    }

    /// `band_segments(window, entrypoint, from, to)`: the span cut at the band's edges for the window under the
    /// regime the entrypoint names. One segment at weight 1 until this is set, so a task spawned without the tables
    /// projects at one rate.
    pub fn with_band_segments(
        self,
        segments: impl Fn(&str, Option<&str>, i64, i64) -> Vec<BandSegment> + Send + Sync + 'static,
    ) -> SharePricer {
        SharePricer {
            band_segments: Arc::new(segments),
            ..self
        }
    }

    /// `week_factor(window, at)`: the factor that turns a share of the model week `window` into a share of the
    /// 7-day window under the cost revision in force at `at`. Every pricer answers none here until it is set.
    pub fn with_week_factor(
        self,
        week_factor: impl Fn(&str, i64) -> Option<f64> + Send + Sync + 'static,
    ) -> SharePricer {
        SharePricer {
            week_factor: Arc::new(week_factor),
            ..self
        }
    }

    pub fn week_factor(&self, window: &str, at: i64) -> Option<f64> {
        (self.week_factor)(window, at)
    }

    /// `regimes(at)`: each named regime of the cost revision in force at `at` with the entrypoints that it lists, the
    /// regimes by name and each list sorted. No named regime until this is set, so a task spawned without the tables
    /// reads the base regime alone.
    pub fn with_regimes(
        self,
        regimes: impl Fn(i64) -> Vec<(String, Vec<String>)> + Send + Sync + 'static,
    ) -> SharePricer {
        SharePricer {
            regimes: Arc::new(regimes),
            ..self
        }
    }

    pub fn regimes(&self, at: i64) -> Vec<(String, Vec<String>)> {
        (self.regimes)(at)
    }

    pub fn rate(
        &self,
        window: &str,
        entrypoint: Option<&str>,
        tier: &str,
        canonical_model: &str,
        burn: &PinBurn,
        at: i64,
    ) -> Option<f64> {
        (self.rate)(window, entrypoint, tier, canonical_model, burn, at)
    }

    pub fn price(
        &self,
        window: &str,
        entrypoint: Option<&str>,
        tier: &str,
        canonical_model: &str,
        usage: PinUsage,
        at: i64,
    ) -> Option<f64> {
        (self.price)(window, entrypoint, tier, canonical_model, usage, at)
    }

    pub fn equivalent(
        &self,
        window: &str,
        entrypoint: Option<&str>,
        canonical_model: &str,
        usage: PinUsage,
        at: i64,
    ) -> Option<f64> {
        (self.equivalent)(window, entrypoint, canonical_model, usage, at)
    }

    pub fn measured(&self, window: &str) -> bool {
        (self.measured)(window)
    }

    /// The segments of `[from, to)`, one at weight 1 over the span where the closure answers none, so no reader
    /// indexes an empty list.
    pub fn band_segments(
        &self,
        window: &str,
        entrypoint: Option<&str>,
        from: i64,
        to: i64,
    ) -> Vec<BandSegment> {
        let segments = (self.band_segments)(window, entrypoint, from, to);
        if segments.is_empty() {
            return vec![BandSegment {
                from,
                to,
                weight: 1.0,
            }];
        }
        segments
    }

    /// The band's weight at one instant: a booking's `burn` was priced at it, so its plain rate is the burn over it.
    pub fn band_weight_at(&self, window: &str, entrypoint: Option<&str>, at: i64) -> f64 {
        self.band_segments(window, entrypoint, at, at.saturating_add(1))
            .first()
            .map_or(1.0, |segment| segment.weight)
    }
}

impl Default for SharePricer {
    /// Prices nothing: a task spawned without the ledger's tables predicts from readings alone.
    fn default() -> Self {
        SharePricer::new(|_, _, _, _, _, _| None)
    }
}

// A closure has no `Debug`, and `RouterConfig` derives it, so the pricer prints its name alone.
impl std::fmt::Debug for SharePricer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharePricer")
    }
}

/// The router's own requests completed on one account since its readings, as `(at, share)` per plan window.
#[derive(Clone, Debug, Default)]
struct Charges(HashMap<String, Vec<(i64, f64)>>);

impl Charges {
    /// The window's entries, empty for a window nothing was charged to.
    fn of(&self, window: &str) -> &[(i64, f64)] {
        self.0.get(window).map_or(&[], Vec::as_slice)
    }

    fn of_mut(&mut self, window: &str) -> &mut Vec<(i64, f64)> {
        self.0.entry(window.to_string()).or_default()
    }
}

/// The shares of a window's `charges` booked after `after` and at or before `until`. Folded from positive zero: an
/// empty `sum` of floats is negative zero, which a JSON reader shows as -0.
fn charged_between(charges: &[(i64, f64)], after: i64, until: i64) -> f64 {
    charges
        .iter()
        .filter(|(at, _)| *at > after && *at <= until)
        .fold(0.0, |sum, (_, share)| sum + share)
}

/// The price of one token of each type; `None` for a type the table cannot price on this model.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rates {
    pub input: Option<f64>,
    pub cache_read: Option<f64>,
    pub write_5m: Option<f64>,
    pub write_1h: Option<f64>,
    pub output: Option<f64>,
}

impl Rates {
    /// Every token type at `rate`.
    pub fn flat(rate: f64) -> Rates {
        Rates {
            input: Some(rate),
            cache_read: Some(rate),
            write_5m: Some(rate),
            write_1h: Some(rate),
            output: Some(rate),
        }
    }
}

/// The rates of a model's prompts longer than `over` tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LongContextRates {
    pub over: u64,
    pub rates: Rates,
}

/// `count` tokens (or tokens a second) at `rate`: nothing burned prices at zero whatever the rate, and a burned
/// type without a rate has no price.
fn priced(count: f64, rate: Option<f64>) -> Option<f64> {
    match rate {
        Some(rate) => Some(count * rate),
        None if count == 0.0 => Some(0.0),
        None => None,
    }
}

/// One second of `burn` at `rates`, each type `priced`, or `None` where a type the pin burns has no rate.
fn burn_at_rates(burn: &PinBurn, rates: Rates) -> Option<f64> {
    Some(
        priced(burn.input, rates.input)?
            + priced(burn.cache_read, rates.cache_read)?
            + priced(burn.write_5m, rates.write_5m)?
            + priced(burn.write_1h, rates.write_1h)?
            + priced(burn.output, rates.output)?,
    )
}

/// A price per token by model and token type; `long_context` the second set of the models priced by prompt length,
/// and `fallback` prices any model the table does not list.
#[derive(Clone, Debug, PartialEq)]
pub struct RateTable {
    pub rows: HashMap<String, Rates>,
    pub long_context: HashMap<String, LongContextRates>,
    pub fallback: Rates,
}

impl RateTable {
    /// Every token of every model at 1, so a burn priced through it is a token count.
    pub fn unit() -> RateTable {
        RateTable {
            rows: HashMap::new(),
            long_context: HashMap::new(),
            fallback: Rates::flat(1.0),
        }
    }

    /// The row `listing::row_for` finds in `rows` (the exact id before the undated one, as the ledger's `entry`
    /// resolves it), at its `long_context` rates when that same key carries them and `prompt_tokens` is above
    /// their `over`, else at its own. A model `rows` has no key for reads `fallback`.
    pub fn rates_for(&self, canonical_model: &str, prompt_tokens: u64) -> Rates {
        // An id the table does not list reads `fallback`: no rate on the cost model's tables, where its pin ranks
        // last, and the dearest listed rate on the dollar tables.
        self.listed_rates(canonical_model, prompt_tokens)
            .unwrap_or(self.fallback)
    }

    /// The rates `rates_for` reads off `rows`, `None` for a model `rows` has no key for.
    fn listed_rates(&self, canonical_model: &str, prompt_tokens: u64) -> Option<Rates> {
        // One key wins for both maps, the exact id before the undated one as the ledger's `entry` resolves it, so
        // a dated row without the block never prices at the undated row's long-context rates.
        let (key, rates) = row_for(canonical_model, |k| self.rows.get_key_value(k))?;
        Some(match self.long_context.get(key) {
            Some(long) if prompt_tokens > long.over => long.rates,
            _ => *rates,
        })
    }

    /// The price of one second of a pin's burn at the set its `prompt_tokens` select; `None` when a type the pin
    /// burns has no rate.
    pub fn price_burn(
        &self,
        canonical_model: &str,
        burn: &PinBurn,
        prompt_tokens: u64,
    ) -> Option<f64> {
        burn_at_rates(burn, self.rates_for(canonical_model, prompt_tokens))
    }

    /// `price_burn` off the rows alone: `None` for a model `rows` has no key for, which `price_burn` prices at
    /// `fallback`.
    pub(crate) fn price_listed_burn(
        &self,
        canonical_model: &str,
        burn: &PinBurn,
        prompt_tokens: u64,
    ) -> Option<f64> {
        burn_at_rates(burn, self.listed_rates(canonical_model, prompt_tokens)?)
    }

    /// Each count times its rate at the set `prompt_tokens` select, summed; `None` when a type with a count has no
    /// rate.
    pub fn price(&self, canonical_model: &str, usage: PinUsage, prompt_tokens: u64) -> Option<f64> {
        let burn = PinBurn {
            input: usage.input as f64,
            cache_read: usage.cache_read as f64,
            write_5m: usage.write_5m as f64,
            write_1h: usage.write_1h as f64,
            output: usage.output as f64,
        };
        self.price_burn(canonical_model, &burn, prompt_tokens)
    }
}

/// Which figure a reader takes for a pin's burn: the share of the account's own window the burn is read on while a
/// subscription account runs on its plan, dollars on an api_key account, a usage-based seat or a subscription account
/// in overage. Serializes as `window_share` or `usd`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BurnUnit {
    Usd,
    WindowShare,
}

impl BurnUnit {
    pub fn as_str(self) -> &'static str {
        match self {
            BurnUnit::Usd => "usd",
            BurnUnit::WindowShare => "window_share",
        }
    }

    pub fn of(kind: AccountKind, usage_based: bool, in_overage: bool) -> BurnUnit {
        match (kind, usage_based || in_overage) {
            (AccountKind::Oauth, false) => BurnUnit::WindowShare,
            (AccountKind::Oauth, true) | (AccountKind::ApiKey, _) => BurnUnit::Usd,
        }
    }

    /// The copy `price_pin` prices on `window`: under `WindowShare` the banded copy on `five_hour`, since the band
    /// weighs that window alone and the meter charged it, and the plain `burn` on every other window. Under `Usd` the
    /// plain `burn`, whatever the window.
    pub fn read(self, pin: &PinRow, window: &str) -> PinBurn {
        match self {
            BurnUnit::WindowShare if window == FIVE_HOUR => pin.burn_banded,
            BurnUnit::WindowShare | BurnUnit::Usd => pin.burn,
        }
    }

    /// The table `rates` prices this unit's copy through: under `WindowShare` the table of `window` for the regime
    /// `entrypoint` names, the base one for `None`, the 5-hour table on `five_hour` and the 7-day table on every other
    /// window. On a model week that table answers the pin's Pro-week figure, without the week's factor, since no caller
    /// asks for the week's own share. Dollars cost the same whatever the entrypoint and the window.
    pub fn table<'a>(
        self,
        rates: &'a BurnRates,
        entrypoint: Option<&str>,
        window: &str,
    ) -> &'a RateTable {
        match self {
            BurnUnit::Usd => &rates.dollars,
            BurnUnit::WindowShare if window == FIVE_HOUR => {
                rates.five_hour.for_entrypoint(entrypoint)
            }
            BurnUnit::WindowShare => rates.seven_day.for_entrypoint(entrypoint),
        }
    }
}

/// The burn averages after which a decayed burn reads zero.
pub const BURN_DECAY_CUTOFF_AVERAGES: i64 = 30;

/// A burn average decayed from its last fold to `now` with time constant `window_ms`, and zero once that fold lies
/// more than `BURN_DECAY_CUTOFF_AVERAGES` time constants back, since the factor alone reaches zero only after about
/// 745 of them, so an idle pin would hold for days a burn that no reader can act on. An average never folded has
/// nothing to decay and reads as stored.
pub fn burn_decayed(burn: f64, burn_at: Option<i64>, now: i64, window_ms: i64) -> f64 {
    match burn_at {
        None => burn,
        Some(at) if now - at > BURN_DECAY_CUTOFF_AVERAGES.saturating_mul(window_ms.max(1)) => 0.0,
        // A report dated before the last fold (two relays' clocks) decays nothing rather than growing it.
        Some(at) => burn * (-((now - at).max(0) as f64) / window_ms.max(1) as f64).exp(),
    }
}

/// The realized speed a write folds in, read as 1 (no slowing known) when it is not finite or not positive, since the
/// demand divides by it.
fn full_speed_unless_positive(realized: f64) -> f64 {
    if realized.is_finite() && realized > 0.0 {
        realized
    } else {
        1.0
    }
}

/// Where a dropped or replaced entry's open span ends: the factor's return where it returned before `reset`, the
/// passed reset of the window it slowed for where that reset is what dropped it, else the entry's last read.
fn span_end(entry: &SlowDownState, reset: Option<i64>) -> i64 {
    match (entry.clear_since, reset) {
        (Some(clear), Some(reset)) => clear.min(reset),
        (Some(clear), None) => clear,
        (None, Some(reset)) => reset,
        (None, None) => entry.read_at,
    }
}

/// The fold a renewal with usage applies at `now`: the average decayed to `now`, plus `tokens` spread over the
/// window, so the average is tokens per second.
pub(crate) fn burn_folded(
    burn: f64,
    burn_at: Option<i64>,
    now: i64,
    window_ms: i64,
    tokens: f64,
) -> f64 {
    burn_decayed(burn, burn_at, now, window_ms) + tokens / (window_ms.max(1) as f64 / 1_000.0)
}

/// Folds `usage` at `now` into the pin's plain, banded, fast and classifier copies, each at its weight. Every copy
/// decays from the shared `burn_at`, so a copy the usage adds nothing to folds at weight 0 and keeps step with the
/// others.
pub(crate) fn fold_usage(
    pin: &mut PinRow,
    usage: &PinUsage,
    [plain, banded, fast, unmetered]: [f64; 4],
    now: i64,
    window_ms: i64,
) {
    let since = pin.burn_at;
    let folded = |copy: PinBurn, weight: f64| {
        let fold = |rate: f64, tokens: u64| {
            burn_folded(rate, since, now, window_ms, tokens as f64 * weight)
        };
        PinBurn {
            cache_read: fold(copy.cache_read, usage.cache_read),
            input: fold(copy.input, usage.input),
            output: fold(copy.output, usage.output),
            write_1h: fold(copy.write_1h, usage.write_1h),
            write_5m: fold(copy.write_5m, usage.write_5m),
        }
    };
    pin.burn = folded(pin.burn, plain);
    pin.burn_banded = folded(pin.burn_banded, banded);
    pin.burn_fast = folded(pin.burn_fast, fast);
    pin.burn_unmetered = folded(pin.burn_unmetered, unmetered);
    pin.burn_at = Some(now);
}

/// Whether the pin's cache entry is still alive at `now`. A pin only auxiliary requests have used since its placement
/// (`auxiliary_only`) is kept warm by those requests, so its last use is the measure, and any other pin reads its last
/// refresh, the last turn that rewrote its prefix.
pub fn warm(pin: &PinRow, now: i64) -> bool {
    now < warm_until(pin)
}

/// The first instant `warm` answers false for the pin. `warm` reads it, so a reader that shows when the cache goes
/// cold cannot disagree with the selector's warmth.
pub fn warm_until(pin: &PinRow) -> i64 {
    let since = if pin.auxiliary_only {
        pin.last_used_at
    } else {
        pin.last_refresh_at
    };
    since + pin.cache_ttl_ms
}

/// Past this age a permit or a ticket is a guard whose drop never reached the table: the relay bounds a
/// stream's silence, not its length, so a request older than the longest turn a client runs is one the table
/// gives up waiting on.
pub const IN_FLIGHT_RECLAIM_MS: i64 = HOUR_MS;

/// The gaps a cycle averages over. Eight arrivals read a change of pace within a few minutes of 30 s turns, under
/// any burn average, and let one long gap under the span fade from the cycle by an eighth with each later turn.
pub const CYCLE_GAPS: u32 = 8;

/// A move's or a placement's booking on its destination: the rewrite and the burn the request will land there,
/// counted by `predicted` until the usage releases it before its charge, the request ends without usage, or the purge
/// gives up on it.
/// Memory only: a restart drops the map with the in-flight requests it belonged to.
#[derive(Clone, Debug, PartialEq)]
pub struct Reservation {
    pub account_id: String,
    /// The wire attempt whose selection booked it, a fact for the record and the expiry event. The map's key is the
    /// request id alone, so a retry in place or a refresh pass keeps the booking and a failover's selection replaces
    /// it.
    pub attempt: u32,
    /// The pin the selection wrote, `None` for a request that pins nothing and still lands its body.
    pub pin: Option<PinKey>,
    /// The canonical model `burn` was priced for: the request's at a placement and the moved pin's at a move.
    /// `demand_shares_and_off_model_weeks` reads its model week to leave out the bookings a Fable reservation stands
    /// for.
    pub model: String,
    /// The entrypoint `burn` was priced under at `booked_at` (the pin's own for a pin's move, the failed-over row's for
    /// a failover's landing, the request's for a fresh session's median), which a reader that weighs the burn over a
    /// span reads its band under. `rewrite` is a one-time share priced under the request's regime, which no reader
    /// weighs over a span. `None` is the base regime.
    pub entrypoint: Option<String>,
    pub booked_at: i64,
    /// The rewrite's share per plan window, what `predicted` adds.
    pub rewrite: BTreeMap<String, f64>,
    /// The pin's burn as share per second per plan window, what `burn_shares` adds.
    pub burn: BTreeMap<String, f64>,
    pub expires_at: i64,
}

/// The rewrite that `bookings` book on `account_id`'s `window`, summed: the live bookings for `RoutingState::reserved`
/// and a round's planned ones for its reservation test, so both count a booking alike.
pub(crate) fn booked_rewrite<'r>(
    bookings: impl IntoIterator<Item = &'r Reservation>,
    account_id: &str,
    window: &str,
) -> f64 {
    bookings
        .into_iter()
        .filter(|reservation| reservation.account_id == account_id)
        .filter_map(|reservation| reservation.rewrite.get(window))
        .fold(0.0, |sum, share| sum + share)
}

/// An account's slow-down on one pool's pins, as the last pinned selection on the account read it, and the span the
/// factor has read under 1 for.
#[derive(Clone, Debug, PartialEq)]
pub struct SlowDownState {
    /// The burn the window can still carry to its reset over the demand, clamped to [0, 1].
    pub factor: f64,
    /// The realized speed, a time-weighted average over the pool's burn average, which the demand divides the pins'
    /// burn by: the burn average lags a change of pace by the same constant.
    pub speed: f64,
    pub read_at: i64,
    /// When the stretch first read over the threshold, cleared once it reads at or under it.
    pub over_since: Option<i64>,
    /// When the factor first read under 1 since the span last closed, the instant the ramp grows from. A return to 1
    /// keeps it through the `SLOW_DOWN_WAIT_MS` wait, so a dip back under 1 inside the wait continues the span and its
    /// ramp.
    pub slowed_since: Option<i64>,
    /// When the factor last returned to 1 inside the span. A dip back under 1 clears it, and the span's close keeps
    /// it as the instant the factor returned.
    pub clear_since: Option<i64>,
    /// The lowest factor read since `slowed_since`, 1 outside a span.
    pub factor_min: f64,
    /// The new holds answered since `slowed_since`, each from its arrival to its deadline, summed, 0 outside a span. A
    /// request rejoining a standing deadline adds nothing, since its wait is the hold already counted.
    pub held_ms: i64,
    /// The count of the new holds `held_ms` sums, 0 outside a span. A request rejoining a standing deadline counts
    /// with the hold it rejoined.
    pub holds: u64,
    /// The read's stretch, kept beside its factor so the pages read the figures the holds apply.
    pub stretch_ms: i64,
    /// The threshold the read compared the stretch to, the pool's `slow_down_stretch_seconds` at the read.
    pub threshold_ms: i64,
    /// The share the stretch test compared with the ceiling at the read, kept so the pages read the test's own figure
    /// rather than rebuild it from the banded demand. `None` where the read's horizon less the threshold lay at or
    /// before the read.
    pub stretch_projection: Option<f64>,
    /// The 5-hour reading's reset at the read, `None` where the reading named none or its reset had passed: the
    /// window the entry was read in, which the stale test compares `read_at` against once the reset has passed.
    pub reset: Option<i64>,
}

impl SlowDownState {
    /// The instant the factor returned to 1, where it has read 1 for the `SLOW_DOWN_WAIT_MS` wait by `now` and so
    /// closed the span.
    pub(crate) fn closed_at(&self, now: i64) -> Option<i64> {
        self.clear_since
            .filter(|clear| now - clear >= SLOW_DOWN_WAIT_MS)
    }

    fn ended(&self, since: i64, end: i64) -> SlowDownEdge {
        SlowDownEdge::Ended {
            since,
            duration_ms: end - since,
            factor_min: self.factor_min,
            held_ms: self.held_ms,
            holds: self.holds,
        }
    }
}

/// One edge of an account's slow-down span, which the task announces as an event.
#[derive(Clone, Debug, PartialEq)]
pub enum SlowDownEdge {
    /// The factor read under 1 for the first time since the span last closed, with the figures of that read: the
    /// demand in share of the 5-hour window per hour. A dip back under 1 inside the `SLOW_DOWN_WAIT_MS` wait continues
    /// the open span and pushes no edge.
    Started {
        factor: f64,
        stretch_ms: i64,
        threshold_ms: i64,
        demand: f64,
        reset: Option<i64>,
    },
    /// The span closed, its length running from `since` to the instant the factor returned to 1, to the passed reset
    /// of the window it slowed for where the reset cleared the entry, or to the entry's last read where the purge or
    /// a clean poll's drop of the 5-hour window dropped the entry before either: the wait that closes a span is not
    /// slowed time. `held_ms` sums the waits of the span's new holds, and `holds` counts them.
    Ended {
        since: i64,
        duration_ms: i64,
        factor_min: f64,
        held_ms: i64,
        /// The count of the span's holds, the waits `held_ms` sums. A request that joined a standing wait counts with
        /// the hold it joined.
        holds: u64,
    },
}

/// A pin's pace: the cycle a slow-down hold is sized from and the hold standing on it.
#[derive(Clone, Debug, PartialEq)]
pub struct PinPace {
    /// The last dispatch of a request of a held class: its arrival, or the end of the hold it waited through, so a
    /// wait never counts as the pin's own gap.
    pub dispatched_at: i64,
    /// The count-weighted mean of the gaps between a dispatch and the next arrival: the first gap whole, then each gap
    /// under the pool's burn average moves it by one over `min(gaps + 1, CYCLE_GAPS)`. `None` until a gap under the
    /// pool's burn average has been measured.
    pub cycle_ms: Option<f64>,
    /// The gaps folded so far, at most `CYCLE_GAPS`: the next fold's share is one over this count plus one, held at
    /// one over `CYCLE_GAPS` once the count is there.
    pub gaps: u32,
    /// The end of the slow-down hold standing on the pin.
    pub deadline: Option<i64>,
}

impl PinPace {
    /// The deadline that still stands at `now`. One at or before `now` stands no longer, though it stays on the pace
    /// until the pin lands elsewhere (`put_pin`), the account's 5-hour window resets, or the pin ends.
    pub fn standing_deadline(&self, now: i64) -> Option<i64> {
        self.deadline.filter(|deadline| *deadline > now)
    }
}

/// The request a moved pin's next requests wait for the head of, the wire attempt whose leg carries it, and the
/// instant its selection dispatched it: the upstream makes a cache entry readable only once the response that
/// writes it has begun, so a request out before that head would write the prefix again. Memory only, as the pace
/// is: the next landing rebuilds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadMark {
    pub request_id: String,
    /// The selection's `attempt`, the leg's number: a failover lands the same request again under the next one.
    pub attempt: u32,
    pub at: i64,
}

/// The utilization of `window` on `pool` above which no move or placement lands and a round fires on the window:
/// `five_hour_ceiling` for the 5-hour window and `weekly_ceiling` for every other name, the 7-day window and each
/// model week, as `window_length_ms` tells the two kinds, so a week added to `MODEL_WINDOWS` takes the weekly
/// fraction with no edit.
pub fn ceiling(pool: &PoolRow, window: &str) -> f64 {
    if window == FIVE_HOUR {
        pool.five_hour_ceiling
    } else {
        pool.weekly_ceiling
    }
}

/// The share of an account's burn one shedding round removes at most.
pub fn shed_cap(pool: &PoolRow) -> f64 {
    pool.shedding.shed_cap
}

/// The time constant a pin's burn average decays with, in milliseconds.
pub fn burn_average_ms(pool: &PoolRow) -> i64 {
    seconds_ms(pool.shedding.burn_average_seconds)
}

/// `burn_average_ms` of the default preset, for a key whose pool left the registry.
pub(crate) fn default_burn_average_ms() -> i64 {
    seconds_ms(phoebis_store::Shedding::default().burn_average_seconds)
}

/// The pause between two shedding rounds on one account, and how long a shed pin keeps off the account that shed it,
/// in milliseconds.
pub fn shed_dwell_ms(pool: &PoolRow) -> i64 {
    seconds_ms(pool.shedding.shed_dwell_seconds)
}

/// Whether `now` is still within the pool's dwell after a round at `round_at`.
pub(crate) fn round_in_dwell(pool: &PoolRow, round_at: i64, now: i64) -> bool {
    now - round_at < shed_dwell_ms(pool)
}

/// Whether `pin` keeps off `account_id`: the account shed it and the pool's dwell has not passed since.
pub(crate) fn keeps_off(pin: &PinRow, account_id: &str, pool: &PoolRow, now: i64) -> bool {
    pin.shed
        .as_ref()
        .is_some_and(|shed| shed.from == account_id && round_in_dwell(pool, shed.at, now))
}

/// Whether the pool runs shedding rounds. Off, the fit gate, the reservations, the projection and the move off a spent
/// account still run, since the switch turns the round off and nothing else.
pub fn load_shedding(pool: &PoolRow) -> bool {
    pool.shedding.load_shedding
}

/// Whether the pool sheds on the Fable reservation: the option on a Pace pool that runs shedding rounds, since only
/// Pace holds a reservation back and the option adds a test to the round that the switch runs.
pub fn reservation_shedding(pool: &PoolRow) -> bool {
    pool.strategy == Strategy::Pace
        && load_shedding(pool)
        && pool.shedding.fable_reservation_shedding
}

/// Whether the pool slows its pins' requests on the 5-hour window.
pub fn slow_down(pool: &PoolRow) -> bool {
    pool.slow_down.slow_down
}

/// The time the slow-down may add to a session before the round takes over, in milliseconds.
pub fn slow_down_stretch_ms(pool: &PoolRow) -> i64 {
    seconds_ms(u64::from(pool.slow_down.slow_down_stretch_seconds))
}

/// The longest one request waits for the slow-down, in milliseconds.
pub fn slow_down_hold_ms(pool: &PoolRow) -> i64 {
    seconds_ms(u64::from(pool.slow_down.slow_down_hold_seconds))
}

/// How long a warm pin stays on an api_key member before the return rule moves it under `always`, in milliseconds.
pub fn return_to_plan_dwell_ms(pool: &PoolRow) -> i64 {
    seconds_ms(u64::from(pool.failover.return_to_plan_dwell_seconds))
}

#[derive(Default)]
struct InFlightTable {
    next_id: u64,
    keys: Slots,
    accounts: Slots,
}

/// The slots taken per owner, a key or an account: each slot's id with the instant it was taken.
#[derive(Default)]
struct Slots(HashMap<String, HashMap<u64, i64>>);

impl Slots {
    fn take(&mut self, owner: &str, id: u64, now: i64) {
        self.0.entry(owner.to_string()).or_default().insert(id, now);
    }

    fn count(&self, owner: &str) -> u32 {
        self.0.get(owner).map(HashMap::len).unwrap_or(0) as u32
    }

    fn holds(&self, owner: &str, id: u64) -> bool {
        self.0
            .get(owner)
            .is_some_and(|slots| slots.contains_key(&id))
    }

    /// Answers whether the slot was still taken. An owner leaves with its last slot.
    fn release(&mut self, owner: &str, id: u64) -> bool {
        let Some(slots) = self.0.get_mut(owner) else {
            return false;
        };
        let released = slots.remove(&id).is_some();
        if slots.is_empty() {
            self.0.remove(owner);
        }
        released
    }

    /// Drops the slots older than `IN_FLIGHT_RECLAIM_MS`, answering how many.
    fn reclaim(&mut self, now: i64) -> usize {
        let mut reclaimed = 0;
        for slots in self.0.values_mut() {
            let before = slots.len();
            slots.retain(|_, taken_at| now - *taken_at <= IN_FLIGHT_RECLAIM_MS);
            reclaimed += before - slots.len();
        }
        self.0.retain(|_, slots| !slots.is_empty());
        reclaimed
    }
}

/// The table and the notifier a freed account slot wakes, shared by the handle, the task and every guard.
#[derive(Default)]
struct InFlightShared {
    table: Mutex<InFlightTable>,
    freed: Notify,
}

impl InFlightShared {
    fn table(&self) -> MutexGuard<'_, InFlightTable> {
        self.table.lock().expect("in-flight table lock poisoned")
    }
}

/// Requests in flight per key and per account, counted from the relay's synchronous calls; shared by the
/// handle and the task. A key permit is one per request, taken before selection and held across every attempt;
/// it counts the key's requests and bounds nothing. An account ticket is one per wire attempt, a token count's
/// excepted (it is bound to no cap), a leg's first taken by the selection that chose the account and each later
/// one at its dial. Each is released exactly once, by its guard's drop, when the response it counts ends.
#[derive(Clone, Default)]
pub struct InFlight(Arc<InFlightShared>);

impl InFlight {
    /// Counts one more request on the key; a key has no cap, so the permit is never refused.
    pub fn try_acquire_key(&self, key_id: &str, now: i64) -> KeyPermit {
        let mut table = self.0.table();
        let id = table.next_id;
        table.next_id += 1;
        table.keys.take(key_id, id, now);
        KeyPermit {
            shared: self.0.clone(),
            key_id: key_id.to_string(),
            id,
        }
    }

    pub fn dispatched(&self, account_id: &str, now: i64) -> AccountTicket {
        let mut table = self.0.table();
        let id = table.next_id;
        table.next_id += 1;
        table.accounts.take(account_id, id, now);
        AccountTicket {
            shared: self.0.clone(),
            account_id: account_id.to_string(),
            id,
        }
    }

    pub fn account(&self, account_id: &str) -> u32 {
        self.0.table().accounts.count(account_id)
    }

    /// Whether the ticket `id` still counts on `account_id`: false once its guard dropped or the hour's reclaim
    /// took it.
    pub fn holds(&self, account_id: &str, id: u64) -> bool {
        self.0.table().accounts.holds(account_id, id)
    }

    pub fn key(&self, key_id: &str) -> u32 {
        self.0.table().keys.count(key_id)
    }

    /// Drops permits and tickets older than `IN_FLIGHT_RECLAIM_MS` (one hour): a guard whose drop never
    /// landed.
    pub fn expire(&self, now: i64) -> usize {
        let reclaimed = {
            let mut table = self.0.table();
            table.keys.reclaim(now) + table.accounts.reclaim(now)
        };
        if reclaimed > 0 {
            self.0.freed.notify_waiters();
        }
        reclaimed
    }

    /// Resolves when `account_id`'s count is under `cap` or at `deadline`, whichever first; true for a slot.
    /// The slot is read, not reserved: the caller's next selection charges it, or finds that another request's
    /// selection already did.
    pub async fn wait_for_slot(&self, account_id: &str, cap: u32, deadline: Instant) -> bool {
        wait_until(&self.0.freed, Some(deadline), || {
            self.account(account_id) < cap
        })
        .await
    }
}

/// Resolves true once `ready` reads true, else at `deadline` with its last read. `None` waits with no timer, for a
/// runtime that may not drive one.
pub async fn wait_until(
    notify: &Notify,
    deadline: Option<Instant>,
    ready: impl Fn() -> bool,
) -> bool {
    loop {
        // Registered before `ready` is read, so a wake landing between the read and the wait still wakes this
        // waiter.
        let woken = notify.notified();
        tokio::pin!(woken);
        woken.as_mut().enable();
        if ready() {
            return true;
        }
        match deadline {
            Some(deadline) => {
                if tokio::time::timeout_at(deadline, woken).await.is_err() {
                    return ready();
                }
            }
            None => woken.await,
        }
    }
}

/// Dropping releases the key's count once; a permit the purge already reclaimed releases nothing.
pub struct KeyPermit {
    shared: Arc<InFlightShared>,
    key_id: String,
    id: u64,
}

impl Drop for KeyPermit {
    fn drop(&mut self) {
        self.shared.table().keys.release(&self.key_id, self.id);
    }
}

/// Dropping releases the account's count once and wakes every waiter on a slot; same reclaim rule.
pub struct AccountTicket {
    shared: Arc<InFlightShared>,
    account_id: String,
    id: u64,
}

impl AccountTicket {
    /// The ticket's id in the in-flight table, which a funding retry's claim names.
    pub fn id(&self) -> u64 {
        self.id
    }
}

impl Drop for AccountTicket {
    fn drop(&mut self) {
        let released = self
            .shared
            .table()
            .accounts
            .release(&self.account_id, self.id);
        if released {
            self.shared.freed.notify_waiters();
        }
    }
}

/// Whether the pin's mark stands: made on its current account. A row carrying a mark made on another account was
/// moved by a write that kept the members, and that mark no longer stands.
pub(crate) fn mark_holds(pin: &PinRow) -> bool {
    standing_mark(pin).is_some()
}

/// The pin's mark while it stands, as `mark_holds` reads it.
pub(crate) fn standing_mark(pin: &PinRow) -> Option<&PinMark> {
    pin.mark.as_ref().filter(|mark| mark.on == pin.account_id)
}

/// How long a lapsed agent's record stands after its pin's last use: the length of the longest window that a burn
/// projects into.
pub(crate) const LAPSED_AGENT_MS: i64 = WEEK_MS;

/// The record `pin` leaves as its agent's when the router takes it at `taken_at`, with `speed` the slow-down speed in
/// force on its account. A cache still warm at the take is lost to the router there, since the router prices the
/// agent's next request as a placement.
fn lapsed_of(pin: &PinRow, speed: f64, taken_at: i64) -> LapsedAgentRow {
    LapsedAgentRow {
        key_id: pin.key_id.clone(),
        session_id: pin.session_id.clone(),
        agent_id: pin.agent_id.clone(),
        model: pin.model.clone(),
        key_generation: pin.key_generation,
        account_id: pin.account_id.clone(),
        incarnation: pin.incarnation,
        last_used_at: pin.last_used_at,
        last_input_tokens: pin.last_input_tokens,
        burn: pin.burn,
        burn_banded: pin.burn_banded,
        burn_fast: pin.burn_fast,
        burn_unmetered: pin.burn_unmetered,
        burn_unmetered_model: pin.burn_unmetered_model.clone(),
        speed,
        thinking_sums: pin.thinking_sums.clone(),
        bind: pin.bind.clone(),
        compacted: pin.compacted,
        auxiliary_only: pin.auxiliary_only,
        cold_at: warm_until(pin).min(taken_at),
    }
}

/// Whether a deleted account's pin stands at `now` as its session's trace: the registry holds no account under the
/// pin's account id, its key stands under the generation the pin names, and the affinity TTL of the key's pool
/// holds the row's last use by the purge's own comparison, a zero TTL holding none. A holder created again under the
/// id is another account, so a move naming the id would book the previous holder's move on it.
pub(crate) fn trace_stands(snapshot: &RegistrySnapshot, pin: &PinRow, now: i64) -> bool {
    snapshot.account(&pin.account_id).is_none()
        && snapshot
            .key_holder(&pin.key_id, pin.key_generation)
            .is_some()
        && snapshot
            .key_pool(&pin.key_id)
            .map(affinity_ttl_ms)
            .is_some_and(|ttl| within_ttl(ttl, pin.last_used_at, now))
}

/// Whether a row last used at `last_used_at` stands inside the affinity TTL `ttl_ms` at `now`. A zero affinity is a TTL
/// every row is past: the pool keeps no session on an account.
pub(crate) fn within_ttl(ttl_ms: i64, last_used_at: i64, now: i64) -> bool {
    ttl_ms > 0 && now - last_used_at <= ttl_ms
}

/// The loaded rounds by pool and account: each row's time, what the dwell between rounds reads.
fn rounds_of(load: &RoutingLoad) -> HashMap<(String, String), i64> {
    load.shed_rounds
        .iter()
        .map(|row| ((row.pool_id.clone(), row.account_id.clone()), row.round_at))
        .collect()
}

/// A funding retry's entry: the wall-clock instant one request may try the `funding_required` account again, which
/// the view shows, and the ordinal that names the entry, which the acknowledgment and a retry's success match, so a
/// backward clock step neither lets one mark's acknowledgment credit another nor lets a retry sent under an older mark
/// clear a newer one. It also holds the incarnation the mark landed on and the account ticket of the attempt that
/// holds the one slot. Memory only: a restart reads the mark with no entry, and the first request after it retries at
/// once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FundingRetry {
    pub retry_at: i64,
    pub incarnation: u64,
    /// The in-flight id of the claiming attempt's `AccountTicket`. The claim lasts while the ticket is in the
    /// table, so a slow upstream head never frees it early.
    pub claimed_by: Option<u64>,
    /// The account's funding ordinal the entry took at the mark's landing, or at the claim that found none after a
    /// restart: one past the account's previous mark or claim, whatever the clock read. It names the entry the mark's
    /// acknowledgment credits, and a retry's success dispatched under a lower one says nothing of the balance this
    /// entry's mark found.
    pub ordinal: u64,
    /// The account row's revision once the writer acknowledged the mark's write, `None` until then. A load that read
    /// the row below it read the registry before the mark landed, so it drops nothing. A mark the fences refused and a
    /// claim, which writes nothing, read 0.
    pub mark_revision: Option<u64>,
}

pub struct RoutingState {
    /// The ledger's standing from its last `Report::Accounting`: while it is degraded a budgeted member's spend rows
    /// may lack a batch the writer still holds. Memory only, so a restart starts clear until the ledger's first
    /// refresh reports again.
    accounting_degraded: bool,
    /// Shared with the handle the way `in_flight` is, so a lookup never waits on a command round trip.
    affinity: Arc<RwLock<AffinityMap>>,
    /// The router's own requests since each account's readings, what `predicted` adds to them. Memory only: a
    /// restart loads the newest readings and predicts from them alone until the next request completes.
    charges: HashMap<String, Charges>,
    cooldowns: HashMap<(String, CooldownScope), CooldownRow>,
    /// The poll's newest extra-usage state per account, loaded at startup from the rows the last run persisted.
    credits: HashMap<String, CreditsState>,
    /// Each account's last funding ordinal, which every mark and every claim that makes an entry takes one past. It
    /// outlives the entries, so an entry made after another's clearing never takes an ordinal a success still in
    /// flight was dispatched under. Memory only: a restart drops every in-flight leg with the router, so the count
    /// starts again at 1.
    funding_ordinals: HashMap<String, u64>,
    /// Each `funding_required` account's retry by account id. Memory only: the store keeps no instant for a mark,
    /// so a restart starts with none.
    funding_retries: HashMap<String, FundingRetry>,
    /// The request each moved pin's next requests wait for the head of, by the pin's key. Memory only, as the paces
    /// are, and it leaves with the row in `take_pin`, so a restart holds none.
    head_marks: HashMap<PinKey, HeadMark>,
    in_flight: InFlight,
    /// Each lapsed agent's record by the key of the pin that the purge took as expired or that a client error released,
    /// that key's dated form once a resolution moved it. A placement of the agent reads the record in place of a fresh
    /// session's figures. Written through and loaded at the start.
    lapsed_agents: HashMap<PinKey, LapsedAgentRow>,
    /// The ledger's last-answered spend per pool member and budgeted period, by `(pool_id, account_id, period)`;
    /// memory only.
    member_spend: HashMap<(String, String, BudgetPeriod), MemberSpend>,
    /// Each account's record of a model week by account id and week, kept for a week and written through, so the peak
    /// hour Pace's reservation reads survives a restart.
    model_week_hours: HashMap<(String, String), WeekHours>,
    next_epoch: u64,
    overage: HashMap<String, OverageEvidence>,
    pins: HashMap<PinKey, PinRow>,
    /// The keys of the pins on each account. Each writer of `pins` keeps it: the load, `insert_pin` and `take_pin`.
    pins_by_account: HashMap<String, HashSet<PinKey>>,
    /// Each pin's open observation, renewal flag, stamp count, mark of its last `bound_account_full`, reset hold and
    /// slow-down totals, by the pin's key. Memory only, so a restart holds none, and an entry leaves with its row in
    /// `take_pin`.
    pin_memory: HashMap<PinKey, PinMemory>,
    /// Each pin's pace by its key, which outlives `take_pin`: a move and a failover's landing write their fresh row
    /// under the same key, and the session's pace does not change with its account. Memory only, so the first request
    /// of a pin after a restart reads none.
    pin_paces: HashMap<PinKey, PinPace>,
    /// The newest turn of the main agent that ended on one of its pins with prompt tokens in its usage since the router
    /// started, a keepalive probe left out, by the pin's key. An entry outlives `take_pin` and leaves where the pin's
    /// pace leaves.
    last_requests: HashMap<PinKey, LastRequest>,
    /// When each window of the projection test first read over the ceiling at a pinned selection, keyed by pool id,
    /// account id and window. Memory only: a restart starts from none. The stamp and the reading's reset it was set
    /// under, `None` where the reading named none.
    projection_over: HashMap<(String, String, String), (i64, Option<i64>)>,
    /// The ledger's tables, which this crate cannot name, handed in by the task; unit tables until then, so a
    /// burn read through them is a token count.
    rates: BurnRates,
    /// When the Fable reservation's test first read an account's 7-day room under its reservation at a pinned
    /// selection, keyed by pool id and account id, beside the windows' stamps in `projection_over`. Memory only, as
    /// they are.
    reservation_over: HashMap<(String, String), i64>,
    /// The moves and placements in flight, by request id: what `predicted` adds beside the charges until the usage
    /// or the end releases each. Memory only, with the in-flight requests it belongs to.
    reservations: HashMap<String, Reservation>,
    /// A folded spelling to the dated id it resolved to, so every lookup below can key a model's rows on the
    /// dated id once it is known, whichever spelling the caller names.
    resolutions: HashMap<String, String>,
    round_robin: HashMap<(String, Tier, String), usize>,
    samples: HashMap<String, UtilizationSample>,
    /// The ledger's share pricer, handed in by the task as `rates` is. Until then one that prices nothing, so a
    /// selection books no reservation and a burn reads empty.
    share: SharePricer,
    /// When the latest shedding round ran on each account, by the id of the pool that ran it and the account id: the
    /// stamp the dwell between rounds reads. The marks live on the pin rows.
    shed_rounds: HashMap<(String, String), i64>,
    /// The span edges the writes and the purge recorded and the task has yet to announce, by pool id and account id.
    slow_down_edges: Vec<(String, String, SlowDownEdge)>,
    /// Each account's slow-down by the id of the pool whose pins it reads and the account id, as the last pinned
    /// selection on the account wrote it. Memory only, as the reservations are: a restart starts every account
    /// unslowed.
    slow_downs: HashMap<(String, String), SlowDownState>,
    /// Each usage-based account's newest head reset with the head's observation, by account id. Memory only: the
    /// persisted credits row keeps the share, and a start takes the newest stored reset from the ledger's start step.
    spend_heads: HashMap<String, (i64, i64)>,
    /// The source and the reset of each usage-based account's share as a poll or a head of this run set it, by
    /// account id. Memory only, with no column: the share a restart loads takes the estimate over its own instant.
    spend_shares: HashMap<String, SpendShare>,
    /// Each pair's learned fact by model, then by the pair with the smaller id first. Written through and loaded at the
    /// start.
    thinking_bindings: HashMap<String, BTreeMap<(String, String), PairFact>>,
    /// The pin of each session's turn that ended last, by key and session id, as the renewal report at a client
    /// stream's end names it, with the account and incarnation it ran on: what a classifier call that follows within
    /// milliseconds judges. Memory only: after a restart the pins' own stamps stand in until the session's next turn
    /// ends.
    turn_ends: HashMap<(String, String), TurnEnd>,
}

/// One pin's open observation, renewal flag, stamp count, mark of its last `bound_account_full`, reset hold and
/// slow-down totals, for as long as its row stands.
#[derive(Default)]
struct PinMemory {
    /// The move whose first answer has yet to say whether the account moved to dropped the thinking of the account
    /// left. A restart inside one teaches nothing, and it leaves with a row that `put_pin` replaces under another
    /// epoch.
    observation: Option<Observation>,
    /// Whether a selection or a completion renewed the pin since its placement. A client error on the request that
    /// created a pin releases the pin only while it reads false: a renewal means the pin serves another turn, however
    /// close in time. No request outlives a restart to report on a loaded pin.
    renewed: bool,
    /// How many times the pin's refresh stamp was written since its row entered the map, by a selection or by a
    /// probe's renewal, 0 where none stamped it.
    stamp: u64,
    /// The binding window and the reset of the reading that raised the pin's last `bound_account_full`, `None` since the
    /// pin's own runway last read above 0.
    full: Option<(String, Option<i64>)>,
    /// The reset hold that a request of the pin's conversation waits through, until that request's next selection or
    /// another reset hold of the pin.
    reset_hold: Option<ResetHold>,
    /// The pin's slow-down holds in one span of its account.
    slow_down: Option<SlowDownTotals>,
}

/// A reset hold that stands on a pin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResetHold {
    pub request_id: String,
    /// The instant of the selection that answered the hold.
    pub since: i64,
    pub until: i64,
    /// The spent window whose reset the request waits for.
    pub window: String,
    /// The count of the holds that the request carried at that selection. The relay appends the wait that it measured
    /// for this hold at that index, so the entry there is the hold's own and the newest entry need not be.
    pub holds: usize,
}

/// The slow-down holds answered for a pin in one span of its account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlowDownTotals {
    /// The `slowed_since` of the span that the totals count.
    pub since: i64,
    pub requests: u64,
    pub held_ms: i64,
}

impl SlowDownTotals {
    fn none(since: i64) -> Self {
        SlowDownTotals {
            since,
            requests: 0,
            held_ms: 0,
        }
    }
}

/// The pin a client turn's stream end renewed, with the account and incarnation it ran on then, which a later move
/// of the pin does not rewrite.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TurnEnd {
    pub key: PinKey,
    pub account_id: String,
    pub incarnation: u64,
}

/// One account's record of a model week for the holder of `incarnation`: the share the router's own requests priced
/// on the week, summed per clock hour by `hour_of`.
#[derive(Clone, Debug, Default, PartialEq)]
struct WeekHours {
    incarnation: u64,
    hours: BTreeMap<i64, f64>,
}

/// What a move showed of a pair's thinking blocks: kept, or bound where the account moved to dropped the blocks the
/// other produced.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Binding {
    Kept,
    /// With the account reason that the answer named, which tells a pair inside one organization whether the drop
    /// happened below the organization.
    Bound(Option<BindingReason>),
}

/// A pair's learned fact with the incarnations of the pair's two holders in the pair's order: an id is reusable, so
/// the fact holds for those holders alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PairFact {
    binding: Binding,
    incarnation_a: u64,
    incarnation_b: u64,
    /// When the answer that taught the fact came, which a resolution's merge of two facts for one pair compares.
    observed_at: i64,
}

/// The fact a stored row holds: a reason stands beside a bound fact alone, as `Observation::binding` learns one.
impl From<&ThinkingBindingRow> for PairFact {
    fn from(row: &ThinkingBindingRow) -> PairFact {
        PairFact {
            binding: if row.bound {
                Binding::Bound(row.reason)
            } else {
                Binding::Kept
            },
            incarnation_a: row.incarnation_a,
            incarnation_b: row.incarnation_b,
            observed_at: row.observed_at,
        }
    }
}

/// Two accounts as the facts key their unordered pair: the smaller id first.
fn pair(account: &str, other: &str) -> (String, String) {
    if account <= other {
        (account.to_string(), other.to_string())
    } else {
        (other.to_string(), account.to_string())
    }
}

/// The model families whose thinking the upstream binds to the organization that produced it, each as the family and
/// the version that a model id spells, by the vendor's page on preserved thinking as of 2026-11-12.
pub const BOUND_THINKING_MODELS: &[&str] = &["fable-5-2", "haiku-5-5", "mythos-5-2", "sonnet-5-5"];

/// Whether `model` is of a listed family and version: the id holds a row's text, and the text ends the id or a hyphen
/// follows it.
pub fn binds_thinking(model: &str) -> bool {
    BOUND_THINKING_MODELS.iter().any(|row| {
        model
            .match_indices(row)
            .any(|(at, _)| matches!(model.as_bytes().get(at + row.len()), None | Some(b'-')))
    })
}

/// A landing that took a session off an account whose thinking it held, open until the landed row's first report with
/// usage says whether the account moved to dropped those blocks.
pub(crate) struct Observation {
    pub(crate) left: String,
    /// The incarnation the row ran on before the move, the left side's holder the learned pair names.
    pub(crate) left_incarnation: u64,
    /// The row's last prompt before the move, which an answer with no member is measured against.
    pub(crate) last_prompt: u64,
}

impl Observation {
    /// What the answer shows of the pair, `None` where it shows nothing: its member where it carries one, bound with
    /// the reason where the member lists a block dropped for an account reason and kept where it lists none, and
    /// without one a `prompt` smaller than the last one before the move reads bound with no reason. The client's
    /// standing prefix entry is no drop the move caused.
    pub(crate) fn binding(
        &self,
        prompt: u64,
        dropped: Option<&BTreeMap<String, DroppedBlocks>>,
    ) -> Option<Binding> {
        match dropped {
            Some(dropped) => {
                // A block dropped for the end user shows a drop below the organization, so it names the fact's reason
                // whatever else the member lists.
                let reason = [BindingReason::EndUser, BindingReason::Organization]
                    .into_iter()
                    .find(|reason| {
                        dropped
                            .keys()
                            .any(|key| account_reason(key) == Some(*reason))
                    });
                Some(reason.map_or(Binding::Kept, |reason| Binding::Bound(Some(reason))))
            }
            None => (prompt < self.last_prompt).then_some(Binding::Bound(None)),
        }
    }
}

/// The clock hour `at` falls in: the instant in milliseconds over `HOUR_MS`, floored.
fn hour_of(at: i64) -> i64 {
    at.div_euclid(HOUR_MS)
}

/// The first clock hour the model week record keeps at `now`. Every hour before it ended more than a week before
/// `now`, past the longest look-back Pace's reservation reads.
pub(crate) fn oldest_kept_hour(now: i64) -> i64 {
    hour_of(now) - WEEK_MS / HOUR_MS
}

impl RoutingState {
    pub fn from_load(load: RoutingLoad) -> RoutingState {
        let next_epoch = load.pins.iter().map(|p| p.epoch).max().unwrap_or(0) + 1;
        let shed_rounds = rounds_of(&load);
        let mut affinity_map = AffinityMap::from_rows(load.affinity);
        for resolution in &load.resolutions {
            affinity_map.learn_resolution(&resolution.spelling, &resolution.dated_id);
        }
        let mut samples: HashMap<String, UtilizationSample> = HashMap::new();
        for row in load.windows {
            let sample = samples.entry(row.account_id).or_default();
            sample.observed_at = sample.observed_at.max(row.observed_at);
            sample.windows.insert(
                row.window,
                WindowReading {
                    utilization: row.utilization,
                    reset: row.reset,
                    observed_at: row.observed_at,
                    source: WindowSource::Stored,
                    plan: row.plan,
                    tier: row.tier,
                },
            );
        }
        // Restored before the first poll answers, and a stored shared window outside the set is dropped as
        // `record_sample` would refuse it, so a restart prices no shared window the account had lost.
        for row in load.window_sets {
            let sample = samples.entry(row.account_id).or_default();
            sample.polled = Some(row.windows.split(',').map(String::from).collect());
            sample.polled_at = Some(row.observed_at);
        }
        for sample in samples.values_mut() {
            for window in [FIVE_HOUR, SEVEN_DAY] {
                if !sample.has_window(window) {
                    sample.windows.remove(window);
                }
            }
        }
        let mut model_week_hours: HashMap<(String, String), WeekHours> = HashMap::new();
        for row in load.model_week_hours {
            let record = model_week_hours
                .entry((row.account_id, row.window))
                .or_default();
            record.incarnation = row.incarnation;
            record.hours.insert(row.hour, row.share);
        }
        let mut thinking_bindings: HashMap<String, BTreeMap<(String, String), PairFact>> =
            HashMap::new();
        for row in load.thinking_bindings {
            let fact = PairFact::from(&row);
            thinking_bindings
                .entry(row.model)
                .or_default()
                .insert((row.account_a, row.account_b), fact);
        }
        let mut pins_by_account: HashMap<String, HashSet<PinKey>> = HashMap::new();
        for pin in &load.pins {
            pins_by_account
                .entry(pin.account_id.clone())
                .or_default()
                .insert(pin.key());
        }
        RoutingState {
            accounting_degraded: false,
            affinity: Arc::new(RwLock::new(affinity_map)),
            charges: HashMap::new(),
            cooldowns: load
                .cooldowns
                .into_iter()
                .map(|c| ((c.account_id.clone(), c.scope.clone()), c))
                .collect(),
            credits: load
                .credits
                .into_iter()
                .map(|row| {
                    (
                        row.account_id,
                        CreditsState {
                            enabled: row.enabled,
                            disabled_reason: row.disabled_reason,
                            utilization: row.utilization,
                            observed_at: row.observed_at,
                            incarnation: row.incarnation,
                        },
                    )
                })
                .collect(),
            funding_ordinals: HashMap::new(),
            funding_retries: HashMap::new(),
            head_marks: HashMap::new(),
            in_flight: InFlight::default(),
            lapsed_agents: load
                .lapsed_agents
                .into_iter()
                .map(|record| (record.key(), record))
                .collect(),
            member_spend: HashMap::new(),
            model_week_hours,
            next_epoch,
            overage: load
                .overage
                .into_iter()
                .map(|o| {
                    (
                        o.account_id.clone(),
                        OverageEvidence {
                            in_use: o.in_use,
                            since: o.since,
                            reset: o.reset,
                            observed_at: o.observed_at,
                            source: o.source,
                            incarnation: o.incarnation,
                        },
                    )
                })
                .collect(),
            pins: load.pins.into_iter().map(|p| (p.key(), p)).collect(),
            pins_by_account,
            pin_memory: HashMap::new(),
            pin_paces: HashMap::new(),
            last_requests: HashMap::new(),
            projection_over: HashMap::new(),
            rates: BurnRates::default(),
            reservation_over: HashMap::new(),
            reservations: HashMap::new(),
            resolutions: load
                .resolutions
                .into_iter()
                .map(|r| (r.spelling, r.dated_id))
                .collect(),
            round_robin: HashMap::new(),
            samples,
            share: SharePricer::default(),
            shed_rounds,
            slow_down_edges: Vec::new(),
            slow_downs: HashMap::new(),
            spend_heads: HashMap::new(),
            spend_shares: HashMap::new(),
            thinking_bindings,
            turn_ends: HashMap::new(),
        }
    }

    pub(crate) fn fresh_epoch(&mut self) -> u64 {
        let e = self.next_epoch;
        self.next_epoch += 1;
        e
    }

    /// The name the state keys a model's rows on: the dated id `model` resolved to, else `model` itself.
    pub fn canonical<'a>(&'a self, model: &'a str) -> &'a str {
        resolved(&self.resolutions, model)
    }

    /// `canonical` applied to a cooldown scope: `model:{spelling}` becomes `model:{dated}`; `account` stays.
    pub fn canonical_scope(&self, scope: &CooldownScope) -> CooldownScope {
        match scope {
            CooldownScope::Model(spelling) => {
                CooldownScope::Model(self.canonical(spelling).to_string())
            }
            other => other.clone(),
        }
    }

    /// `canonical` applied to a lane's model part, the one ahead of its last three: a lane composed under a
    /// spelling before its resolution landed then names the model its pin and entries were relaned to.
    pub fn canonical_lane(&self, lane: &str) -> String {
        lane_with_model(lane, |model| self.canonical(model))
    }

    /// `key` under the dated id its model resolved to. The lookups run on every selection and renewal, so a key is
    /// built only for a model that resolved to another id.
    fn canonical_key<'k>(&self, key: &'k PinKey) -> Cow<'k, PinKey> {
        match self.resolutions.get(&key.model) {
            Some(dated) => Cow::Owned(PinKey {
                model: dated.clone(),
                ..key.clone()
            }),
            None => Cow::Borrowed(key),
        }
    }

    pub fn pin(&self, key: &PinKey) -> Option<&PinRow> {
        self.pins.get(&*self.canonical_key(key))
    }

    /// The lapsed agent's record under `key`, found as `pin` finds a row.
    pub(crate) fn lapsed_agent(&self, key: &PinKey) -> Option<&LapsedAgentRow> {
        self.lapsed_agents.get(&*self.canonical_key(key))
    }

    /// Every lapsed agent's record, in no order.
    pub(crate) fn lapsed_records(&self) -> impl Iterator<Item = &LapsedAgentRow> + '_ {
        self.lapsed_agents.values()
    }

    /// Takes the lapsed agent's record under `key` off the state, found as `pin` finds a row.
    pub(crate) fn take_lapsed_agent(&mut self, key: &PinKey) -> Option<LapsedAgentRow> {
        let key = self.canonical_key(key);
        self.lapsed_agents.remove(&*key)
    }

    /// Keeps `record` under its pin's key in place of the record the key held, as the purge keeps an expired pin's.
    pub(crate) fn keep_lapsed_agent(&mut self, record: LapsedAgentRow) {
        self.lapsed_agents.insert(record.key(), record);
    }

    /// The record `pin` leaves as its agent's under its key's `pool` when the router takes it at `now`, with the
    /// slow-down speed in force on its account then.
    pub(crate) fn lapsed_record_of(
        &self,
        pool: &PoolRow,
        pin: &PinRow,
        now: i64,
    ) -> LapsedAgentRow {
        lapsed_of(pin, self.slow_down_speed(pool, &pin.account_id, now), now)
    }

    /// The held pin to change in place, found as `pin` finds it: a change that keeps the epoch, as a renewal's.
    pub(crate) fn pin_mut(&mut self, key: &PinKey) -> Option<&mut PinRow> {
        let key = self.canonical_key(key);
        self.pins.get_mut(&*key)
    }

    /// A fresh pin under a key another pin held (a release that lands the session elsewhere) takes the old one off
    /// its account with its mark and starts unrenewed. A renewal keeps the epoch and the renewal. Either way the row
    /// carries the mark and the auxiliary-only flag as the caller stamped them. A fresh pin on another account than the
    /// row it replaces clears the slow-down deadline standing on the key's pace and the slow-down totals of the pin,
    /// which read the account left, and keeps the cycle and the last dispatch: the hold was sized for the source's
    /// window, and the new account's own factor decides the next one. A fresh pin with no row to replace counts as such
    /// a landing, since a move and a failover take the row off the source before they write.
    pub(crate) fn put_pin(&mut self, mut pin: PinRow) {
        pin.model = self.canonical(&pin.model).to_string();
        let key = pin.key();
        let epoch = pin.epoch;
        let account_id = pin.account_id.clone();
        let replaced = self.insert_pin(key.clone(), pin);
        let landed = match replaced {
            Some(replaced) if replaced.epoch == epoch => false,
            replaced => {
                let landed = replaced.is_none_or(|replaced| replaced.account_id != account_id);
                if let Some(memory) = self.pin_memory.get_mut(&key) {
                    memory.renewed = false;
                    memory.observation = None;
                    if landed {
                        memory.slow_down = None;
                    }
                }
                landed
            }
        };
        if landed {
            if let Some(pace) = self.pin_paces.get_mut(&key) {
                pace.deadline = None;
            }
        }
    }

    /// Records that a selection or a completion renewed the pin under the key since its placement.
    pub(crate) fn mark_renewed(&mut self, key: &PinKey) {
        let key = self.canonical_key(key);
        if !self.pins.contains_key(&*key) {
            return;
        }
        if let Some(memory) = self.pin_memory.get_mut(&*key) {
            memory.renewed = true;
            return;
        }
        self.pin_memory.insert(
            key.into_owned(),
            PinMemory {
                renewed: true,
                ..PinMemory::default()
            },
        );
    }

    /// Whether the pin under the key was renewed since its placement.
    pub fn renewed_since_placement(&self, key: &PinKey) -> bool {
        self.pin_memory
            .get(&*self.canonical_key(key))
            .is_some_and(|memory| memory.renewed)
    }

    /// Raises the stamp count of the pin under the key where its refresh stamp is written, and answers the raised
    /// count.
    pub(crate) fn raise_stamp(&mut self, key: &PinKey) -> u64 {
        if let Some(memory) = self.pin_memory.get_mut(key) {
            memory.stamp += 1;
            return memory.stamp;
        }
        self.pin_memory.insert(
            key.clone(),
            PinMemory {
                stamp: 1,
                ..PinMemory::default()
            },
        );
        1
    }

    /// The stamp count of the pin under the key, 0 where nothing stamped it since its row entered the map.
    pub(crate) fn stamp_of(&self, key: &PinKey) -> u64 {
        self.pin_memory.get(key).map_or(0, |memory| memory.stamp)
    }

    /// Marks the pin whose agent ended (a subagent's `end_turn`, the companion's release, the end of its session that
    /// the companion reported, a new instance of the companion that took its session over from a silent one) and
    /// answers whether it marked one, so the caller writes the marked row: false where no pin stands under the key or
    /// its mark stood already. The pool's keep reads the mark, the pin and its cache stay, and the pin's next request
    /// clears it.
    pub(crate) fn mark_ended(&mut self, key: &PinKey) -> bool {
        match self.pin_mut(key) {
            Some(pin) if !pin.ended => {
                pin.ended = true;
                true
            }
            _ => false,
        }
    }

    /// Marks every pin the agent holds under the key and session as `mark_ended` marks one, and answers the rows it
    /// marked for the write.
    pub(crate) fn mark_agent_ended(
        &mut self,
        key_id: &str,
        session_id: &str,
        agent_id: &str,
    ) -> Vec<PinRow> {
        self.pins
            .values_mut()
            .filter(|pin| {
                pin.key_id == key_id
                    && pin.session_id == session_id
                    && pin.agent_id == agent_id
                    && !pin.ended
            })
            .map(|pin| {
                pin.ended = true;
                pin.clone()
            })
            .collect()
    }

    /// Sets the keepalive's stop on every pin the agent holds under the key and session, or clears it where `stopped`
    /// is false, as `mark_agent_ended` walks them, and answers the rows that changed for the write.
    pub(crate) fn mark_keepalive_stopped(
        &mut self,
        key_id: &str,
        session_id: &str,
        agent_id: &str,
        stopped: bool,
    ) -> Vec<PinRow> {
        self.pins
            .values_mut()
            .filter(|pin| {
                pin.key_id == key_id
                    && pin.session_id == session_id
                    && pin.agent_id == agent_id
                    && pin.keepalive_stopped != stopped
            })
            .map(|pin| {
                pin.keepalive_stopped = stopped;
                pin.clone()
            })
            .collect()
    }

    /// Clears the mark of the pin under the key and answers whether one stood, so the caller writes the cleared row.
    pub(crate) fn clear_ended(&mut self, key: &PinKey) -> bool {
        match self.pin_mut(key) {
            Some(pin) if pin.ended => {
                pin.ended = false;
                true
            }
            _ => false,
        }
    }

    pub(crate) fn remove_pin(&mut self, key: &PinKey) -> Option<PinRow> {
        let key = self.canonical_key(key);
        self.take_pin(&key)
    }

    /// The one way a pin leaves the map, by a move, a fail-over, an expiry, a release or the purge. The row leaves
    /// with its mark, which the caller reads off the answer to say what cleared it, and with the key's open
    /// observation, which the row's first client answer with usage settles.
    fn take_pin(&mut self, key: &PinKey) -> Option<PinRow> {
        let pin = self.pins.remove(key)?;
        self.unindex_pin(&pin.account_id, key);
        self.head_marks.remove(key);
        self.pin_memory.remove(key);
        Some(pin)
    }

    /// Inserts `row` under `key` into `pins` and into its account's key set, takes the key off the set of a replaced
    /// row on another account, and answers the replaced row.
    fn insert_pin(&mut self, key: PinKey, row: PinRow) -> Option<PinRow> {
        let account_id = row.account_id.clone();
        let replaced = self.pins.insert(key.clone(), row);
        if let Some(replaced) = replaced
            .as_ref()
            .filter(|replaced| replaced.account_id != account_id)
        {
            self.unindex_pin(&replaced.account_id, &key);
        }
        self.pins_by_account
            .entry(account_id)
            .or_default()
            .insert(key);
        replaced
    }

    fn unindex_pin(&mut self, account_id: &str, key: &PinKey) {
        self.pins_by_account
            .get_mut(account_id)
            .expect("a held pin's account has a key set")
            .remove(key);
    }

    /// Opens `observation` under `key` in place of the one the key held.
    pub(crate) fn open_observation(&mut self, key: &PinKey, observation: Observation) {
        self.pin_memory.entry(key.clone()).or_default().observation = Some(observation);
    }

    /// Takes the open observation under `key` off the state.
    pub(crate) fn take_observation(&mut self, key: &PinKey) -> Option<Observation> {
        self.pin_memory
            .get_mut(key)
            .and_then(|memory| memory.observation.take())
    }

    /// The binding window and the reset that raised the last `bound_account_full` of the pin under `key`.
    pub(crate) fn full_mark(&self, key: &PinKey) -> Option<&(String, Option<i64>)> {
        self.pin_memory
            .get(key)
            .and_then(|memory| memory.full.as_ref())
    }

    /// Keeps `mark` as the window and the reset of the pin's last `bound_account_full` under `key`, or clears it.
    pub(crate) fn set_full_mark(&mut self, key: &PinKey, mark: Option<(String, Option<i64>)>) {
        match mark {
            Some(mark) => self.pin_memory.entry(key.clone()).or_default().full = Some(mark),
            None => {
                if let Some(memory) = self.pin_memory.get_mut(key) {
                    memory.full = None;
                }
            }
        }
    }

    /// The reset hold that stands on the pin under `key`.
    pub(crate) fn reset_hold(&self, key: &PinKey) -> Option<&ResetHold> {
        self.pin_memory
            .get(key)
            .and_then(|memory| memory.reset_hold.as_ref())
    }

    /// Stands `hold` on the pin under `key` in place of the one that stood.
    pub(crate) fn stand_reset_hold(&mut self, key: &PinKey, hold: ResetHold) {
        self.pin_memory.entry(key.clone()).or_default().reset_hold = Some(hold);
    }

    /// Takes the reset hold off the pin under `key` where it stands for `request_id`.
    pub(crate) fn take_reset_hold(&mut self, key: &PinKey, request_id: &str) -> Option<ResetHold> {
        self.pin_memory
            .get_mut(key)?
            .reset_hold
            .take_if(|hold| hold.request_id == request_id)
    }

    /// Counts a slow-down hold of `held_ms` on the pin under `key` into the totals of the span that opened at `since`.
    /// Totals of another span leave.
    pub(crate) fn count_slow_down_hold(&mut self, key: &PinKey, since: i64, held_ms: i64) {
        let totals = self.slow_down_totals(key, since);
        self.pin_memory.entry(key.clone()).or_default().slow_down = Some(SlowDownTotals {
            requests: totals.requests + 1,
            held_ms: totals.held_ms.saturating_add(held_ms),
            ..totals
        });
    }

    /// The slow-down totals of the pin under `key` in the span that opened at `since`, with no request where the totals
    /// count another span.
    pub(crate) fn slow_down_totals(&self, key: &PinKey, since: i64) -> SlowDownTotals {
        self.pin_memory
            .get(key)
            .and_then(|memory| memory.slow_down)
            .filter(|totals| totals.since == since)
            .unwrap_or(SlowDownTotals::none(since))
    }

    /// Takes the slow-down totals of the span that opened at `since` off the pin under `key`, as `slow_down_totals`
    /// reads them. Totals of another span stay.
    pub(crate) fn take_slow_down_totals(&mut self, key: &PinKey, since: i64) -> SlowDownTotals {
        self.pin_memory
            .get_mut(key)
            .and_then(|memory| memory.slow_down.take_if(|totals| totals.since == since))
            .unwrap_or(SlowDownTotals::none(since))
    }

    /// The next index into `cohort` for a pool's tier under round robin. The key carries the cohort because
    /// `resolve` builds a candidate list per model: a singleton model and a three-account model share a pool and
    /// a tier but rotate apart, and a cohort whose membership changed is a key of its own that starts at 0. An
    /// account id is a slug, so joining the sorted ids names one cohort and no other; the caller sorts, and an
    /// unsorted cohort would split one rotation into several. In memory, so a restart starts every round again.
    /// Only a placement passes the turn on (`advance`): a held request lands nowhere, so the account it named
    /// keeps its turn for the placement that follows.
    pub(crate) fn round_robin_next(
        &mut self,
        pool_id: &str,
        tier: Tier,
        cohort: &[&str],
        advance: bool,
    ) -> usize {
        let index = self.round_robin_turn(pool_id, tier, cohort);
        if advance {
            self.round_robin
                .insert((pool_id.to_string(), tier, cohort.join(",")), index + 1);
        }
        index
    }

    /// The index `round_robin_next` answers for the cohort now, with the turn left where it is: what a round's plan
    /// reads, so the destination it names is the one the pin's own placement draws when nothing changes before it.
    pub(crate) fn round_robin_turn(&self, pool_id: &str, tier: Tier, cohort: &[&str]) -> usize {
        let key = (pool_id.to_string(), tier, cohort.join(","));
        self.round_robin
            .get(&key)
            .map_or(0, |slot| slot % cohort.len())
    }

    /// The later deadline always wins, as in the store, and `set_at` advances on its own whenever the
    /// incoming rejection is the newer one. The row keeps the higher of the two spend shares while it stands, since a
    /// spend does not fall inside its window. A row past its deadline takes the incoming share. True when the
    /// deadline, `set_at` or the share moved, which is what puts the row on the writer. The row beside the flag is the
    /// one the map holds after the merge.
    pub fn record_cooldown(&mut self, mut row: CooldownRow) -> (bool, &CooldownRow) {
        row.scope = self.canonical_scope(&row.scope);
        let key = (row.account_id.clone(), row.scope.clone());
        let current = match self.cooldowns.entry(key) {
            Entry::Vacant(vacant) => return (true, vacant.insert(row)),
            Entry::Occupied(occupied) => occupied.into_mut(),
        };
        // The deadline only ever grows, but every rejection dates itself whatever deadline it announces: a
        // repeat under the standing one still moves the fence recovery has to be newer than, or a sample
        // taken between the two rejections clears a row the upstream had just set again.
        let later_deadline = row.until > current.until;
        let later_rejection = row.set_at > current.set_at;
        let set_at = current.set_at.max(row.set_at);
        let spend_share = match (current.spend_share, row.spend_share) {
            _ if current.until <= row.set_at => row.spend_share,
            (Some(standing), Some(incoming)) => Some(standing.max(incoming)),
            (standing, incoming) => standing.or(incoming),
        };
        let share_moved = spend_share != current.spend_share;
        if later_deadline {
            *current = row;
        }
        current.set_at = set_at;
        current.spend_share = spend_share;
        (later_deadline || later_rejection || share_moved, current)
    }

    pub fn clear_cooldown(&mut self, account_id: &str, scope: &CooldownScope) -> bool {
        self.cooldowns
            .remove(&(account_id.to_string(), scope.clone()))
            .is_some()
    }

    /// The live rate-limit rows on the account that `sample` shows recovered: the window the row answers for (a
    /// model row's is the model's own week, or the shared week for a model with no week of its own) has allowance
    /// again, read from a sample taken after the rejection that set the row. A window the sample never read is not
    /// evidence, and neither is a row no usage window answers for. A claim on a shared window the account's set lacks
    /// recovers as an unnamed claim does, once every shared window the set still has reads under 1.0. A row already
    /// past its deadline is left to the purge tick, which says so. Only an OAuth account is ever sampled, which is what
    /// keeps an api-key account's rows out of here without a registry lookup. `usage_based` is the account's class. A
    /// usage-based seat is held by its spend alone, which no plan window measures, so the function answers no row for a
    /// seat: its rate-limit rows lift at the credits poll, on a clear or at their deadline.
    pub fn recovered_cooldowns(
        &self,
        account_id: &str,
        usage_based: bool,
        sample: &UtilizationSample,
        now: i64,
    ) -> Vec<CooldownRow> {
        if usage_based {
            return Vec::new();
        }
        let below = |window: &str| sample.reading(window).is_some_and(|r| r.utilization < 1.0);
        let recovered = |row: &CooldownRow| {
            // A deadline the upstream handed out names no window, whatever the row's scope, so a reading is a
            // guess about which window the rejection was for.
            if row.window == RETRY_AFTER_WINDOW {
                return false;
            }
            // A model row recovers on the model's own week, or on the shared week for a model with no week of its
            // own: its window keeps the upstream's claim, which the client reads, and the spend cap's claim names no
            // family's week.
            if let CooldownScope::Model(model) = &row.scope {
                return below(window_for(model));
            }
            // A claim on a window the set has since dropped waits for a reading that never comes, so it falls through.
            match row.window.as_str() {
                FIVE_HOUR if self.has_window(account_id, FIVE_HOUR) => below(FIVE_HOUR),
                SEVEN_DAY if self.has_window(account_id, SEVEN_DAY) => below(SEVEN_DAY),
                // Any other representative claim: it does not say which shared window was exhausted, so the
                // account is only back once every shared window of its set has allowance.
                _ => [FIVE_HOUR, SEVEN_DAY]
                    .into_iter()
                    .filter(|window| self.has_window(account_id, window))
                    .all(below),
            }
        };
        let mut rows: Vec<_> = self
            .cooldowns
            .values()
            .filter(|row| {
                row.account_id == account_id
                    && row.reason == RATE_LIMIT_REASON
                    && row.until > now
                    && sample.observed_at > row.set_at
                    && recovered(row)
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| a.scope.cmp(&b.scope));
        rows
    }

    /// The live row that blocks `canonical_model` on the account, the later of the account-wide and the model row.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cooldown(
        &self,
        account_id: &str,
        canonical_model: &str,
        now: i64,
    ) -> Option<&CooldownRow> {
        self.blocking_cooldown(account_id, canonical_model, now, false)
    }

    /// The later of the account's live rows `cooldown_holds` answers true for, the model canonicalized as
    /// `cooldown` does; for a standard request it answers what `cooldown` answers, an account row winning a tie.
    pub fn blocking_cooldown(
        &self,
        account_id: &str,
        canonical_model: &str,
        now: i64,
        fast: bool,
    ) -> Option<&CooldownRow> {
        if self.cooldowns.is_empty() {
            return None;
        }
        let canonical_model = self.canonical(canonical_model);
        let mut held: Option<&CooldownRow> = None;
        let mut key = (account_id.to_string(), CooldownScope::Account);
        // An earlier scope wins a tie, so the scopes are probed in this order.
        for scope in [
            CooldownScope::Account,
            CooldownScope::Fast,
            CooldownScope::FastCredits,
            CooldownScope::Model(canonical_model.to_string()),
        ] {
            key.1 = scope;
            if let Some(row) = self.cooldowns.get(&key).filter(|row| {
                row.until > now && cooldown_holds(&row.scope, &row.window, canonical_model, fast)
            }) {
                if held.is_none_or(|held| held.until < row.until) {
                    held = Some(row);
                }
            }
        }
        held
    }

    /// Only a newer reading replaces the held one, so a slow poll cannot roll the state back; a reading of another
    /// holder of the id is no timeline to be newer than.
    pub fn record_credits(&mut self, account_id: &str, state: CreditsState) -> bool {
        if self.credits.get(account_id).is_some_and(|held| {
            held.incarnation == state.incarnation && held.observed_at >= state.observed_at
        }) {
            return false;
        }
        self.credits.insert(account_id.to_string(), state);
        true
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn credits(&self, account_id: &str) -> Option<&CreditsState> {
        self.credits.get(account_id)
    }

    /// The credits state of the holder `incarnation` names: one a previous holder of the id left, which the purge
    /// tick drops only on its next pass, says nothing about the account the id names now.
    pub fn credits_of(&self, account_id: &str, incarnation: u64) -> Option<&CreditsState> {
        self.credits
            .get(account_id)
            .filter(|state| state.incarnation == incarnation)
    }

    /// `credits_of` the id's current holder in `snapshot`, `None` for an id the snapshot does not hold.
    pub(crate) fn holder_credits(
        &self,
        snapshot: &RegistrySnapshot,
        account_id: &str,
    ) -> Option<&CreditsState> {
        snapshot
            .incarnation(account_id)
            .and_then(|incarnation| self.credits_of(account_id, incarnation))
    }

    /// The newest head's spend reset of a usage-based account with its observation, `None` until a head carried one.
    pub fn spend_head(&self, account_id: &str) -> Option<(i64, i64)> {
        self.spend_heads.get(account_id).copied()
    }

    /// The head reset a reading at `observed_at` was taken under: the newest head's reset where that head was observed
    /// at or before the reading, else `None`, so a poll that lands between two heads lapses at the first head's reset.
    fn head_reset_for(&self, account_id: &str, observed_at: i64) -> Option<i64> {
        self.spend_head(account_id)
            .filter(|(_, held_at)| *held_at <= observed_at)
            .map(|(reset, _)| reset)
    }

    /// Folds a usage-based account's head: the share into the credits state (persisted as the poll's is) and the
    /// reset beside it. False when the reading is older than the one held, or names no share: the answer is whether
    /// the credits state moved, the write the caller persists.
    pub fn record_spend_head(
        &mut self,
        account_id: &str,
        utilization: Option<f64>,
        reset: Option<i64>,
        observed_at: i64,
        incarnation: u64,
    ) -> bool {
        if let Some(reset) = reset {
            if self
                .spend_heads
                .get(account_id)
                .is_none_or(|(_, held_at)| *held_at < observed_at)
            {
                self.spend_heads
                    .insert(account_id.to_string(), (reset, observed_at));
            }
        }
        let Some(utilization) = utilization else {
            return false;
        };
        // A head before any poll, or after one of another holder, has no flag to keep: the head came, so the
        // spend window answered, and a later poll replaces this state by holder and age.
        let held = self.credits_of(account_id, incarnation).cloned();
        let state = match held {
            Some(held) if held.observed_at >= observed_at => return false,
            Some(held) => CreditsState {
                utilization: Some(utilization),
                observed_at,
                ..held
            },
            None => CreditsState {
                enabled: true,
                disabled_reason: None,
                utilization: Some(utilization),
                observed_at,
                incarnation,
            },
        };
        self.credits.insert(account_id.to_string(), state);
        // A head that names the share alone was read under the reset an earlier head named, as a poll is.
        let reset = spend_reading_reset(
            observed_at,
            reset.or_else(|| self.head_reset_for(account_id, observed_at)),
        );
        self.spend_shares.insert(
            account_id.to_string(),
            SpendShare {
                source: "head",
                reset,
                observed_at,
            },
        );
        true
    }

    /// Marks the share a poll just set on a usage-based account. A poll names no reset, so the share lapses at the
    /// held head reset observed at or before the poll where that is still ahead of it, else at the estimate over the
    /// poll's instant.
    pub(crate) fn record_poll_share(&mut self, account_id: &str, observed_at: i64) {
        let reset = spend_reading_reset(observed_at, self.head_reset_for(account_id, observed_at));
        self.spend_shares.insert(
            account_id.to_string(),
            SpendShare {
                source: "poll",
                reset,
                observed_at,
            },
        );
    }

    /// The share `state` carries at `now`, with the source of the reading that set it in this run. A reading of
    /// this run lapses at the reset kept beside it, and the persisted share a restart loads at the estimate over its
    /// own instant, since the registry keeps the share with no reset beside it.
    fn live_share(
        &self,
        account_id: &str,
        state: &CreditsState,
        now: i64,
    ) -> (Option<f64>, Option<&'static str>) {
        let share = self
            .spend_shares
            .get(account_id)
            .filter(|share| share.observed_at == state.observed_at);
        let reset = share.map_or_else(
            || spend_reading_reset(state.observed_at, None),
            |share| share.reset,
        );
        (
            state.utilization.filter(|_| now < reset),
            share.map(|share| share.source),
        )
    }

    /// The spend window of a usage-based account at `now`: the head's reset while it is ahead of `now`, else
    /// `spend_reset_estimate(now)` marked `Estimated`. The share reads `None` once `now` reaches the reset it was
    /// read under (`spend_reading_reset` of its reading). `None` for an account the class does not hold.
    pub fn spend_window(
        &self,
        snapshot: &RegistrySnapshot,
        account_id: &str,
        now: i64,
    ) -> Option<SpendWindow> {
        if !snapshot.usage_based(account_id) {
            return None;
        }
        let head = self
            .spend_head(account_id)
            .filter(|(reset, _)| *reset > now);
        let (reset, reset_source) = match head {
            Some((reset, _)) => (reset, SpendResetSource::Head),
            None => (spend_reset_estimate(now), SpendResetSource::Estimated),
        };
        let held = self.holder_credits(snapshot, account_id);
        let (utilization, share_source) = held.map_or((None, None), |state| {
            self.live_share(account_id, state, now)
        });
        // The newest of the share's reading and the head whose reset the window reads.
        let observed_at = held
            .map(|state| state.observed_at)
            .into_iter()
            .chain(head.map(|(_, at)| at))
            .max();
        Some(SpendWindow {
            utilization,
            share_source,
            reset,
            reset_source,
            observed_at,
        })
    }

    /// The fast lane's credits read of the id's current holder in `snapshot`, `None` for an id the snapshot does not
    /// hold: `CreditsState::blocked_with_share` over the share `spend_window` reads for a usage-based account, so the
    /// cap blocks nothing past the reset its share was read under while the poll's reason and the disabled flag still
    /// do, and over the stored share for every other account.
    pub fn credits_blocked(
        &self,
        snapshot: &RegistrySnapshot,
        account_id: &str,
        now: i64,
    ) -> Option<&str> {
        let state = self.holder_credits(snapshot, account_id)?;
        let share = if snapshot.usage_based(account_id) {
            self.live_share(account_id, state, now).0
        } else {
            state.utilization
        };
        state.blocked_with_share(share)
    }

    /// Drops the overage evidence of every account `snapshot` classes usage-based: a row stored before the class
    /// existed would otherwise hold the account in overage until its reset. The registry's row stays as written,
    /// so each start drops it again until the account's own cascade removes it.
    pub fn drop_usage_based_overage(&mut self, snapshot: &RegistrySnapshot) {
        self.overage
            .retain(|account_id, _| !snapshot.usage_based(account_id));
    }

    /// Marks each restored affinity entry whose own lifetime ended before `now`, the load's instant, as fired: no
    /// stored column says whether the stopped build wrote its event.
    pub(crate) fn mark_restored_lapses(&mut self, now: i64) {
        self.affinity
            .write()
            .expect("affinity lock poisoned")
            .mark_restored_lapses(now);
    }

    /// Drops each pin's thinking sum whose holder `snapshot` no longer carries: the id left the registry, or it was
    /// deleted and created again since the sum was summed, and a new holder produced none of those blocks. The pass
    /// writes nothing: the row's next write carries the map, and a start drops a stored sum of a gone holder again.
    pub fn drop_thinking_sums_of_gone_holders(&mut self, snapshot: &RegistrySnapshot) {
        for pin in self.pins.values_mut() {
            pin.thinking_sums
                .retain(|account_id, sum| snapshot.holder(account_id, sum.incarnation).is_some());
        }
    }

    /// Whether a move of `model`'s session between the two accounts drops the blocks that the other account produced.
    /// The pair's own fact stands above each other reading. With none, the two accounts' organization ids in `snapshot`
    /// decide, each the one that the upstream's answers named last, else the stored identity's: two accounts of two
    /// organizations read bound where the model holds a bound fact for any pair, two accounts of one organization where
    /// the model holds a bound fact with the end user's reason, and a pair with an account of no known organization
    /// where the model holds a bound fact for any pair. For a model that `BOUND_THINKING_MODELS` lists, two accounts of
    /// two organizations read bound with no fact of any pair. `false` for each other model with no facts.
    pub fn bound(
        &self,
        snapshot: &RegistrySnapshot,
        model: &str,
        account: &str,
        other: &str,
    ) -> bool {
        let pairs = self.thinking_bindings.get(model);
        if let Some(fact) = pairs.and_then(|pairs| pairs.get(&pair(account, other))) {
            return matches!(fact.binding, Binding::Bound(_));
        }
        let facts = || pairs.into_iter().flat_map(|pairs| pairs.values());
        match (snapshot.organization(account), snapshot.organization(other)) {
            // The upstream keeps the blocks inside the organization that produced them, so a listed model drops them
            // from the first move between two organizations, and for each other model a bound fact of any pair reaches
            // the pair until the pair's own move shows otherwise.
            (Some(organization), Some(other_organization))
                if organization != other_organization =>
            {
                binds_thinking(model)
                    || facts().any(|fact| matches!(fact.binding, Binding::Bound(_)))
            }
            // Only a drop below the organization reaches a pair inside one.
            (Some(_), Some(_)) => {
                facts().any(|fact| fact.binding == Binding::Bound(Some(BindingReason::EndUser)))
            }
            // An unknown organization can be either, so the pair keeps the reading that spreads one drop to every
            // pair.
            _ => facts().any(|fact| matches!(fact.binding, Binding::Bound(_))),
        }
    }

    /// Records what a move of `model`'s session from `left` to `served` showed, with the account reason that its answer
    /// named, in place of the pair's fact, and answers the row the store writes. Each side is an account id with the
    /// incarnation the move ran on.
    pub(crate) fn learn_binding(
        &mut self,
        model: &str,
        left: (&str, u64),
        served: (&str, u64),
        binding: Binding,
        at: i64,
    ) -> ThinkingBindingRow {
        let ((account_a, incarnation_a), (account_b, incarnation_b)) = if left.0 <= served.0 {
            (left, served)
        } else {
            (served, left)
        };
        let (bound, reason) = match binding {
            Binding::Kept => (false, None),
            Binding::Bound(reason) => (true, reason),
        };
        let row = ThinkingBindingRow {
            model: model.to_string(),
            account_a: account_a.to_string(),
            incarnation_a,
            account_b: account_b.to_string(),
            incarnation_b,
            bound,
            observed_at: at,
            reason,
        };
        self.thinking_bindings
            .entry(row.model.clone())
            .or_default()
            .insert(
                (row.account_a.clone(), row.account_b.clone()),
                PairFact::from(&row),
            );
        row
    }

    /// Every live cooldown row of one account, whatever its scope, in no particular order. `cooldown` answers
    /// the one row that blocks a model; this is for a reader asking whether anything on the account is still
    /// standing.
    pub fn cooldowns_of<'a>(
        &'a self,
        account_id: &'a str,
        now: i64,
    ) -> impl Iterator<Item = &'a CooldownRow> + 'a {
        self.cooldowns
            .values()
            .filter(move |row| row.account_id == account_id && row.until > now)
    }

    pub fn cooldowns(&self) -> Vec<CooldownRow> {
        let mut v: Vec<_> = self.cooldowns.values().cloned().collect();
        v.sort_by(|a, b| (&a.account_id, &a.scope).cmp(&(&b.account_id, &b.scope)));
        v
    }

    /// The account's next funding ordinal, which the entry a mark or a claim makes takes.
    fn next_funding_ordinal(&mut self, account_id: &str) -> u64 {
        let ordinal = self
            .funding_ordinals
            .entry(account_id.to_string())
            .or_default();
        *ordinal += 1;
        *ordinal
    }

    /// Stamps the account's retry `interval_ms` past `now` under the mark's `incarnation` and the account's next
    /// ordinal, frees the slot, since the attempt that held it ended in this mark, and answers the ordinal: two marks
    /// in one millisecond, or either side of a clock stepped back, still name two entries, so the first one's
    /// acknowledgment cannot credit the second.
    pub fn funding_marked(
        &mut self,
        account_id: &str,
        incarnation: u64,
        now: i64,
        interval_ms: i64,
    ) -> u64 {
        let ordinal = self.next_funding_ordinal(account_id);
        self.funding_retries.insert(
            account_id.to_string(),
            FundingRetry {
                retry_at: now.saturating_add(interval_ms),
                incarnation,
                claimed_by: None,
                ordinal,
                mark_revision: None,
            },
        );
        ordinal
    }

    /// The writer finished the mark's write for `account_id` under `incarnation`, the entry `ordinal` names: landed
    /// at `revision`, or refused by its fences. A newer entry under the same incarnation stays unacknowledged.
    pub fn funding_written(
        &mut self,
        account_id: &str,
        incarnation: u64,
        ordinal: u64,
        revision: Option<u64>,
    ) {
        if let Some(retry) = self.funding_retries.get_mut(account_id).filter(|retry| {
            retry.incarnation == incarnation
                && retry.ordinal == ordinal
                && retry.mark_revision.is_none()
        }) {
            retry.mark_revision = Some(revision.unwrap_or(0));
        }
    }

    pub fn funding_cleared(&mut self, account_id: &str) {
        self.funding_retries.remove(account_id);
    }

    /// Whether a mark newer than the one `ordinal` names stands on the account, the fence a retry's success reads,
    /// whatever the clock read.
    pub fn funding_marked_since(&self, account_id: &str, ordinal: u64) -> bool {
        self.funding_retries
            .get(account_id)
            .is_some_and(|retry| retry.ordinal > ordinal)
    }

    /// Whether a `funding_required` account may take a request at `now`: at once with no entry, as after a restart,
    /// else once its retry is due and no live attempt holds the slot.
    pub fn funding_retry_admits(&self, account_id: &str, now: i64) -> bool {
        let Some(retry) = self.funding_retries.get(account_id) else {
            return true;
        };
        now >= retry.retry_at
            && retry
                .claimed_by
                .is_none_or(|id| !self.in_flight.holds(account_id, id))
    }

    /// Hands the slot to the attempt `ticket` counts and answers the ordinal of the entry it claimed, the mark the
    /// attempt is dispatched under. An account with no entry for `incarnation`, as after a restart, gets one due at
    /// `now` under the account's next ordinal, so the next request finds the slot taken.
    pub fn claim_funding_retry(
        &mut self,
        account_id: &str,
        incarnation: u64,
        ticket: u64,
        now: i64,
    ) -> u64 {
        match self.funding_retries.get_mut(account_id) {
            Some(retry) if retry.incarnation == incarnation => {
                retry.claimed_by = Some(ticket);
                retry.ordinal
            }
            _ => {
                let ordinal = self.next_funding_ordinal(account_id);
                self.funding_retries.insert(
                    account_id.to_string(),
                    FundingRetry {
                        retry_at: now,
                        incarnation,
                        claimed_by: Some(ticket),
                        ordinal,
                        mark_revision: Some(0),
                    },
                );
                ordinal
            }
        }
    }

    /// Keeps an entry only while `snapshot` reads its account `FundingRequired` under the entry's incarnation, so a
    /// Clear, a re-pairing or a deletion that reached the registry drops it. Under the same incarnation an entry whose
    /// mark the writer has not acknowledged, or one the snapshot reads at a row revision below the mark's, stays
    /// whatever the snapshot reads, since that load read the registry before the mark's write landed.
    pub fn reconcile_funding_retries(&mut self, snapshot: &RegistrySnapshot) {
        self.funding_retries.retain(|account_id, retry| {
            snapshot
                .holder(account_id, retry.incarnation)
                .is_some_and(|account| {
                    account.state == AccountState::FundingRequired
                        || retry
                            .mark_revision
                            .is_none_or(|written| account.revision < written)
                })
        });
    }

    /// Each entry's `(account_id, retry_at)`, sorted by account, for the account view.
    pub fn funding_retries(&self) -> Vec<(String, i64)> {
        let mut v: Vec<_> = self
            .funding_retries
            .iter()
            .map(|(id, retry)| (id.clone(), retry.retry_at))
            .collect();
        v.sort();
        v
    }

    /// Only newer evidence replaces the current state, so a slow response cannot roll it back.
    pub fn record_overage(&mut self, account_id: &str, evidence: OverageEvidence) -> bool {
        let current = self.overage.get(account_id);
        if current.is_some_and(|c| c.observed_at >= evidence.observed_at) {
            return false;
        }
        let since = since_of(current, &evidence);
        self.overage.insert(
            account_id.to_string(),
            OverageEvidence { since, ..evidence },
        );
        true
    }

    /// `OverageEvidence::stands` over the account's evidence; false without evidence.
    pub fn in_overage(&self, account_id: &str, now: i64, fallback_ms: i64) -> bool {
        self.overage
            .get(account_id)
            .is_some_and(|e| e.stands(now, fallback_ms))
    }
    pub fn overage(&self, account_id: &str) -> Option<&OverageEvidence> {
        self.overage.get(account_id)
    }
    pub fn overages(&self) -> Vec<(String, OverageEvidence)> {
        let mut v: Vec<_> = self
            .overage
            .iter()
            .map(|(id, e)| (id.clone(), e.clone()))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// When the account counts as cooled under `never`: the latest reset among its exhausted shared windows (the
    /// evidence's `reset`, which both paths build through `latest_full_reset`), else `fallback_ms` (the bootstrap's
    /// `cooldown_fallback_seconds`) past the observation and then re-checked, because a permanent skip would
    /// need an operator to notice.
    pub fn overage_deadline(&self, account_id: &str, fallback_ms: i64) -> Option<i64> {
        let evidence = self.overage.get(account_id).filter(|e| e.in_use)?;
        Some(evidence.reset.unwrap_or(evidence.observed_at + fallback_ms))
    }

    /// Folds `sample` in window by window and stores each reading as read, a head's as well as a poll's. A reading
    /// lands only when it is newer than the one already stored for that name, so an api_key head that carries one
    /// model's buckets never erases another model's, and a shared window the set lacks lands only from the poll that
    /// puts it back in the set. A moved plan window's charges observed at or before the new reading are dropped, since
    /// the reading carries them. Past `MAX_BUCKETS_PER_ACCOUNT` bucket windows the oldest readings leave, and a window
    /// that left is not reported as moved. Then, under `poll` with at least one shared window in the sample and the
    /// sample newer than `polled_at`, drops each shared window the sample lacks (its reading, its charges, and for the
    /// 5-hour window its slow-down entries, each span's `Ended` edge closing where `purge_slow_downs` closes one) and
    /// sets `polled` to the shared windows the sample carries and `polled_at` to its `observed_at`. A head, and a poll
    /// older than the set, drop nothing and write no set.
    pub fn record_sample(
        &mut self,
        account_id: &str,
        sample: UtilizationSample,
        now: i64,
    ) -> Recorded {
        if sample.windows.is_empty() {
            return Recorded::default();
        }
        let carried: BTreeSet<String> = [FIVE_HOUR, SEVEN_DAY]
            .into_iter()
            .filter(|window| sample.windows.contains_key(*window))
            .map(String::from)
            .collect();
        let current = self.samples.entry(account_id.to_string()).or_default();
        // A body with no shared window is no reading of the account, so it settles nothing, and a poll that drains
        // after a newer one would delete a reading the newer one carries.
        let settles = sample.poll
            && !carried.is_empty()
            && current.polled_at.is_none_or(|at| sample.observed_at > at);
        let mut moved = Vec::new();
        for (window, reading) in sample.windows {
            // The set the newest clean poll named bounds what a head, or a poll older than it, lands.
            if !settles && !current.has_window(&window) {
                continue;
            }
            let newer = current
                .windows
                .get(&window)
                .is_none_or(|existing| reading.observed_at > existing.observed_at);
            if newer {
                // Looked up rather than created: most of a sample's names (the api_key and fast buckets) are never
                // charged.
                if let Some(charges) = self
                    .charges
                    .get_mut(account_id)
                    .and_then(|c| c.0.get_mut(&window))
                {
                    charges.retain(|(at, _)| *at > reading.observed_at);
                }
                current.windows.insert(window.clone(), reading);
                moved.push(window);
            }
        }
        // An account asked for many models would otherwise grow a bucket per model between two purge ticks.
        let buckets = current
            .windows
            .keys()
            .filter(|window| is_bucket_window(window))
            .count();
        if buckets > MAX_BUCKETS_PER_ACCOUNT {
            let mut oldest: Vec<(i64, String)> = current
                .windows
                .iter()
                .filter(|(window, _)| is_bucket_window(window))
                .map(|(window, reading)| (reading.observed_at, window.clone()))
                .collect();
            oldest.sort();
            for (_, window) in oldest.into_iter().take(buckets - MAX_BUCKETS_PER_ACCOUNT) {
                current.windows.remove(&window);
                moved.retain(|w| *w != window);
            }
        }
        let mut dropped = Vec::new();
        if settles {
            for window in [FIVE_HOUR, SEVEN_DAY] {
                if !carried.contains(window) && current.windows.remove(window).is_some() {
                    if let Some(charges) = self.charges.get_mut(account_id) {
                        charges.0.remove(window);
                    }
                    dropped.push(window.to_string());
                }
            }
            current.polled = Some(carried);
            current.polled_at = Some(sample.observed_at);
        }
        if !moved.is_empty() || !dropped.is_empty() {
            current.observed_at = current
                .windows
                .values()
                .map(|r| r.observed_at)
                .max()
                .unwrap_or(0);
        }
        // A slow-down reads the 5-hour window, so its spans end with the window rather than at the purge an hour on.
        if dropped.iter().any(|window| window == FIVE_HOUR) {
            let mut ended: Vec<(String, String)> = self
                .slow_downs
                .keys()
                .filter(|(_, account)| account == account_id)
                .cloned()
                .collect();
            ended.sort();
            for key in ended {
                if let Some(entry) = self.slow_downs.remove(&key) {
                    self.end_slow_down(&key, &entry, now);
                }
            }
        }
        Recorded { moved, dropped }
    }

    /// Books the shares on their windows at `at`; a window with no entry keeps its reading. A charge lives until a
    /// reading observed after it lands on its window, or a week.
    pub fn charge(&mut self, account_id: &str, at: i64, shares: &[(&str, f64)]) {
        let charges = self.charges.entry(account_id.to_string()).or_default();
        for (window, share) in shares {
            let entries = charges.of_mut(window);
            entries.push((at, *share));
            // No window outlives a week, so a charge older than that is past every reset it could count toward.
            entries.retain(|(booked, _)| *booked >= at - WEEK_MS);
        }
    }

    /// The shares booked on the account's `window` after `after` and at or before `until`: the router's own figure
    /// between two readings, which a head's truncated percent can leave out.
    pub(crate) fn charged_between(
        &self,
        account_id: &str,
        window: &str,
        after: i64,
        until: i64,
    ) -> f64 {
        let charges = self
            .charges
            .get(account_id)
            .map_or(&[][..], |c| c.of(window));
        charged_between(charges, after, until)
    }

    /// One window's reading at `now`, what every reader of a plan window takes. Before the reading's reset, or
    /// with none named: the reading, plus the share of the router's own requests completed on the account since
    /// it was observed. At or past the reset: zero plus the share of the requests completed since the reset; a
    /// weekly window's reset advanced by whole weeks past `now`, a 5-hour window's `None` until the next reading
    /// names one. A reading the router's own figure moved names `Predicted` as its source. One nothing moved keeps
    /// its own. `None` while the account holds no reading of the window.
    pub fn predicted(&self, account_id: &str, window: &str, now: i64) -> Option<WindowReading> {
        let reading = self.samples.get(account_id)?.reading(window)?;
        let since = |after: i64| self.charged_between(account_id, window, after, i64::MAX);
        // A booking counts whatever the reading's age: no reading carries a charge that has not happened.
        let reserved = self.reserved(account_id, window);
        match reading.reset {
            Some(reset) if reset <= now => match window {
                // The weekly windows reset at the same weekday time every week, so the reading's reset names every
                // later one; the 5-hour window opens with the next request and names its reset in the next reading.
                w if w.starts_with(SEVEN_DAY) => {
                    let next = reset + ((now - reset) / WEEK_MS + 1) * WEEK_MS;
                    Some(WindowReading {
                        utilization: since(next - WEEK_MS) + reserved,
                        reset: Some(next),
                        observed_at: reading.observed_at,
                        source: WindowSource::Predicted,
                        plan: reading.plan,
                        tier: reading.tier,
                    })
                }
                _ => Some(WindowReading {
                    utilization: since(reset) + reserved,
                    reset: None,
                    observed_at: reading.observed_at,
                    source: WindowSource::Predicted,
                    plan: reading.plan,
                    tier: reading.tier,
                }),
            },
            _ => {
                let charged = since(reading.observed_at) + reserved;
                Some(WindowReading {
                    utilization: reading.utilization + charged,
                    source: if charged != 0.0 {
                        WindowSource::Predicted
                    } else {
                        reading.source
                    },
                    ..reading
                })
            }
        }
    }

    /// When the account's `window` started, read from the stored reading and never from `predicted`, which drops a
    /// passed 5-hour reset: the reset less the window's length while the reset lies after `now`, the passed reset
    /// itself for a 5-hour reading at or before `now` (the window opened there with the account's next request, and the
    /// next reading names the new reset), a passed weekly reset rolled forward by whole weeks as `predicted` rolls it,
    /// less `WEEK_MS`, and `None` for a reading that names no reset or for no reading at all. The hold on the 5-hour
    /// round reads it. The start lies at or after `now` for a reset more than a window's length ahead, which the hold
    /// reads as no age.
    pub fn window_started(&self, account_id: &str, window: &str, now: i64) -> Option<i64> {
        let reset = self.samples.get(account_id)?.windows.get(window)?.reset?;
        Some(if window.starts_with(SEVEN_DAY) {
            // A weekly reset names every later one, so a passed reset rolls forward as `predicted` rolls it.
            let next = if reset > now {
                reset
            } else {
                reset + ((now - reset) / WEEK_MS + 1) * WEEK_MS
            };
            next - WEEK_MS
        } else if reset > now {
            reset - crate::select::FIVE_HOUR_MS
        } else {
            reset
        })
    }

    /// `sample`, the account's stored one, with each plan window replaced by its prediction at `now`, the api_key and
    /// fast-lane buckets as read: what `RouterHandle::samples` answers.
    pub fn predict_sample(
        &self,
        account_id: &str,
        mut sample: UtilizationSample,
        now: i64,
    ) -> UtilizationSample {
        let plan: Vec<String> = sample
            .windows
            .keys()
            .filter(|window| is_plan_window(window))
            .cloned()
            .collect();
        for window in plan {
            if let Some(predicted) = self.predicted(account_id, &window, now) {
                sample.windows.insert(window, predicted);
            }
        }
        sample
    }

    /// The stored rows of `windows` on the account, for the writer.
    pub fn window_rows(
        &self,
        account_id: &str,
        windows: &[String],
        incarnation: u64,
    ) -> Vec<WindowRow> {
        let Some(sample) = self.samples.get(account_id) else {
            return Vec::new();
        };
        windows
            .iter()
            .filter_map(|window| {
                let reading = sample.reading(window)?;
                Some(WindowRow {
                    account_id: account_id.to_string(),
                    incarnation,
                    observed_at: reading.observed_at,
                    plan: reading.plan,
                    reset: reading.reset,
                    tier: reading.tier,
                    utilization: reading.utilization,
                    window: window.clone(),
                })
            })
            .collect()
    }

    pub fn sample(&self, account_id: &str) -> Option<&UtilizationSample> {
        self.samples.get(account_id)
    }

    /// `UtilizationSample::has_window` on the account's stored sample, true for an account without one.
    pub fn has_window(&self, account_id: &str, window: &str) -> bool {
        self.samples
            .get(account_id)
            .is_none_or(|sample| sample.has_window(window))
    }

    /// The plan windows `model` draws that the account's set holds, the ones every pricing reader walks: a shared
    /// window the account's newest clean poll lacked has no reading to wait for.
    pub(crate) fn plan_windows_held<'a>(
        &'a self,
        account_id: &'a str,
        model: &str,
    ) -> impl Iterator<Item = &'static str> + 'a {
        plan_windows(model).filter(move |window| self.has_window(account_id, window))
    }

    /// The row of the account's set for the writer, `None` while the set is unset.
    pub fn window_set_row(&self, account_id: &str, incarnation: u64) -> Option<WindowSetRow> {
        let sample = self.samples.get(account_id)?;
        let windows = sample.polled.as_ref()?;
        Some(WindowSetRow {
            account_id: account_id.to_string(),
            incarnation,
            observed_at: sample.polled_at?,
            windows: windows
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(","),
        })
    }

    /// The row that persists `state` for `account_id`.
    pub(crate) fn credits_row(account_id: &str, state: &CreditsState) -> CreditsRow {
        CreditsRow {
            account_id: account_id.to_string(),
            incarnation: state.incarnation,
            enabled: state.enabled,
            disabled_reason: state.disabled_reason.clone(),
            utilization: state.utilization,
            observed_at: state.observed_at,
        }
    }

    pub(crate) fn forget_sample(&mut self, account_id: &str) {
        self.samples.remove(account_id);
        self.charges.remove(account_id);
        self.credits.remove(account_id);
        self.spend_heads.remove(account_id);
        self.spend_shares.remove(account_id);
    }

    /// Every account's latest reading, by id: one snapshot for a caller that evaluates thresholds over all of them.
    pub fn samples(&self) -> Vec<(String, UtilizationSample)> {
        let mut out: Vec<_> = self
            .samples
            .iter()
            .map(|(id, s)| (id.clone(), s.clone()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// The shared in-flight table this state's selections read the cap against: the same one the handle a test
    /// dispatches through would hold a ticket on, so a test can seed the cap without a handle.
    pub fn in_flight(&self) -> &InFlight {
        &self.in_flight
    }

    pub(crate) fn set_in_flight(&mut self, in_flight: InFlight) {
        self.in_flight = in_flight;
    }

    /// Set by the task at spawn from its config, and by a test that prices a selection through its own closures.
    pub fn set_share(&mut self, share: SharePricer) {
        self.share = share;
    }

    pub fn share(&self) -> &SharePricer {
        &self.share
    }

    /// The named regimes of the cost revision in force at `now`, as the share pricer names them: each by name with the
    /// entrypoints that it lists, sorted.
    pub(crate) fn regimes(&self, now: i64) -> Vec<(String, Vec<String>)> {
        self.share.regimes(now)
    }

    /// Books under the request's id, replacing a booking the request already holds (a failover's new selection).
    pub fn book_reservation(&mut self, request_id: &str, reservation: Reservation) {
        self.reservations
            .insert(request_id.to_string(), reservation);
    }

    /// The `Usage` and `Ended` paths: the booking leaves and nothing is charged, `None` when the request holds none.
    /// The usage arm calls it before `charge`, which it calls on every usage as today.
    pub fn release_reservation(&mut self, request_id: &str) -> Option<Reservation> {
        self.reservations.remove(request_id)
    }

    /// Every booking at or past its `expires_at`, removed, for the purge's events.
    pub fn expire_reservations(&mut self, now: i64) -> Vec<(String, Reservation)> {
        let mut expired: Vec<String> = self
            .reservations
            .iter()
            .filter(|(_, reservation)| reservation.expires_at <= now)
            .map(|(request_id, _)| request_id.clone())
            .collect();
        // One order for the purge's events, whatever the map's.
        expired.sort();
        expired
            .into_iter()
            .filter_map(|request_id| {
                self.reservations
                    .remove(&request_id)
                    .map(|reservation| (request_id, reservation))
            })
            .collect()
    }

    /// The live reservations' rewrite on the account and window summed, what `predicted` adds.
    pub fn reserved(&self, account_id: &str, window: &str) -> f64 {
        booked_rewrite(self.reservations.values(), account_id, window)
    }

    /// The account's slow-down entry on the pool as written, whatever the pool's switch or the window's reset reads
    /// now.
    pub fn slow_down_state(&self, pool_id: &str, account_id: &str) -> Option<&SlowDownState> {
        self.slow_downs
            .get(&(pool_id.to_string(), account_id.to_string()))
    }

    /// The read's write, once per pinned selection on the account: the factor from the read, the speed folded toward
    /// `realized` (`speed x w + realized x (1 - w)` with `w = exp(-(now - read_at) / average_ms)`, the first write
    /// taking `realized` whole), `over_since` stamped while the read's stretch is over its threshold and cleared at or
    /// under it, and the span the factor reads under 1 for opened and tracked, its `slowed_since` the instant the ramp
    /// grows from. A read of 1 stamps `clear_since` and leaves the span open, so a dip back under 1 inside
    /// `SLOW_DOWN_WAIT_MS` continues it and its ramp, and `take_slow_down_edges` closes it once the factor has read 1
    /// for the wait. A span that opens records its start from this read, after the end of a span whose wait ran out
    /// before any drain closed it. An entry read before its window's passed reset is replaced: its open span ends by
    /// that reset, the deadline standing on each of the account's pins drops, and this read writes the entry afresh as
    /// a first write does. Answers the entry as written, the read's stretch and threshold beside its factor.
    pub fn write_slow_down(
        &mut self,
        pool_id: &str,
        account_id: &str,
        read: &SlowDownRead,
        realized: f64,
        now: i64,
        average_ms: i64,
    ) -> &SlowDownState {
        debug_assert!(
            realized.is_finite() && realized > 0.0,
            "a realized speed is positive and finite: {realized}"
        );
        let realized = full_speed_unless_positive(realized);
        let over = read.stretch_ms > read.threshold_ms;
        let slowed = read.factor < 1.0;
        let key = (pool_id.to_string(), account_id.to_string());
        // An entry read before its window's passed reset is the old window's: its span ends by that reset, and no speed
        // or stamp of it carries into the window this read opens.
        if self
            .slow_downs
            .get(&key)
            .and_then(|entry| self.stale_reset(account_id, entry, now))
            .is_some()
        {
            let stale = self
                .slow_downs
                .remove(&key)
                .expect("the entry was just read");
            self.end_slow_down(&key, &stale, now);
            self.drop_slow_down_deadlines(account_id);
        }
        let mut opened = !self.slow_downs.contains_key(&key) && slowed;
        let mut ended = None;
        self.slow_downs
            .entry(key)
            .and_modify(|entry| {
                let w = (-((now - entry.read_at).max(0) as f64) / average_ms.max(1) as f64).exp();
                entry.speed = entry.speed * w + realized * (1.0 - w);
                entry.factor = read.factor;
                entry.stretch_ms = read.stretch_ms;
                entry.threshold_ms = read.threshold_ms;
                entry.stretch_projection = read.stretch_projection(now);
                entry.read_at = now;
                entry.reset = read.reset;
                entry.over_since = over.then(|| entry.over_since.unwrap_or(now));
                // A span whose factor has read 1 for the wait ended at the return, though no drain has closed it yet: a
                // selection can land before the purge tick that would, and the dip it reads opens a span of its own.
                if let (true, Some(since), Some(clear)) =
                    (slowed, entry.slowed_since, entry.closed_at(now))
                {
                    ended = Some(entry.ended(since, clear));
                    entry.slowed_since = None;
                }
                match (slowed, entry.slowed_since) {
                    (true, Some(_)) => {
                        entry.factor_min = entry.factor_min.min(read.factor);
                        entry.clear_since = None;
                    }
                    (true, None) => {
                        entry.slowed_since = Some(now);
                        entry.clear_since = None;
                        entry.factor_min = read.factor;
                        entry.held_ms = 0;
                        entry.holds = 0;
                        opened = true;
                    }
                    (false, Some(_)) => {
                        entry.clear_since.get_or_insert(now);
                    }
                    (false, None) => {}
                }
            })
            .or_insert_with(|| SlowDownState {
                factor: read.factor,
                speed: realized,
                read_at: now,
                reset: read.reset,
                over_since: over.then_some(now),
                slowed_since: slowed.then_some(now),
                clear_since: None,
                factor_min: read.factor.min(1.0),
                held_ms: 0,
                holds: 0,
                stretch_ms: read.stretch_ms,
                threshold_ms: read.threshold_ms,
                stretch_projection: read.stretch_projection(now),
            });
        if let Some(edge) = ended {
            self.slow_down_edges
                .push((pool_id.to_string(), account_id.to_string(), edge));
        }
        if opened {
            self.slow_down_edges.push((
                pool_id.to_string(),
                account_id.to_string(),
                SlowDownEdge::Started {
                    factor: read.factor,
                    stretch_ms: read.stretch_ms,
                    threshold_ms: read.threshold_ms,
                    demand: read.demand * 3_600.0,
                    reset: read.reset,
                },
            ));
        }
        self.slow_downs
            .get(&(pool_id.to_string(), account_id.to_string()))
            .expect("the entry was just written")
    }

    /// The span edges to announce at `now`: those the writes and the purge recorded, in the order they were recorded,
    /// then one end per span whose factor has read 1 for `SLOW_DOWN_WAIT_MS`, its length from `slowed_since` to
    /// `clear_since`. A closed span leaves the entry unslowed with its figures reset and `clear_since` the instant the
    /// factor last returned to 1. Every entry is read, so an account that returned to 1 and went quiet ends its span at
    /// the next purge tick without a selection.
    pub fn take_slow_down_edges(&mut self, now: i64) -> Vec<(String, String, SlowDownEdge)> {
        let mut edges = std::mem::take(&mut self.slow_down_edges);
        let mut closed: Vec<(String, String, SlowDownEdge)> = self
            .slow_downs
            .iter_mut()
            .filter_map(|((pool_id, account_id), entry)| {
                let since = entry.slowed_since?;
                let clear = entry.closed_at(now)?;
                let edge = entry.ended(since, clear);
                entry.slowed_since = None;
                entry.factor_min = 1.0;
                entry.held_ms = 0;
                entry.holds = 0;
                Some((pool_id.clone(), account_id.clone(), edge))
            })
            .collect();
        // The map's order is no order, and the events land in the ledger in the order they are emitted.
        closed.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
        edges.extend(closed);
        edges
    }

    /// Adds a slow-down hold's length to the entry's `held_ms`, the span's held time, and counts the hold in `holds`.
    /// Nothing while no span is open: the hold belongs to a span that stands, and a request rejoining a standing
    /// deadline is not passed here, so two requests of one pin waiting to one instant count once.
    pub fn add_slow_down_held(&mut self, pool_id: &str, account_id: &str, held_ms: i64) {
        if let Some(entry) = self
            .slow_downs
            .get_mut(&(pool_id.to_string(), account_id.to_string()))
            .filter(|entry| entry.slowed_since.is_some())
        {
            entry.held_ms = entry.held_ms.saturating_add(held_ms);
            entry.holds = entry.holds.saturating_add(1);
        }
    }

    /// The passed reset the entry was read before, where there is one: the later of the stored 5-hour reading's
    /// reset and the entry's own among those at or before `now`. A head's whole seconds and a poll's milliseconds
    /// spell one reset two ways under a second apart, and whichever spelling has passed answers, since an entry
    /// read before either was read in the old window. A reading that names no reset, as a poll of an idle window
    /// does, and no reading at all add no candidate, so the entry's own reset answers alone. `None` while no
    /// candidate has passed.
    fn stale_reset(&self, account_id: &str, entry: &SlowDownState, now: i64) -> Option<i64> {
        let reading = self
            .samples
            .get(account_id)
            .and_then(|sample| sample.reading(FIVE_HOUR))
            .and_then(|reading| reading.reset);
        let passed = [reading, entry.reset]
            .into_iter()
            .flatten()
            .filter(|reset| *reset <= now)
            .max()?;
        (entry.read_at < passed).then_some(passed)
    }

    /// Whether the entry was read before the passed reset of the window it was read in, so it is the old window's.
    pub fn slow_down_stale(&self, account_id: &str, entry: &SlowDownState, now: i64) -> bool {
        self.stale_reset(account_id, entry, now).is_some()
    }

    /// The entry in force for the account on the pool at `now`: `None` at once for a pool whose switch is off, whatever
    /// lingers until the purge tick drops it, `None` for an entry read before its window's passed reset, so every
    /// reader sees the window's reset clear the account at once, and `None` where no entry stands, an api_key account,
    /// an untiered account or one with no 5-hour reading (which writes no entry) and an account no pinned selection has
    /// read since the last purge or restart. The test reads the reset and not the window's start: `window_started`
    /// opens the new window with the account's next request, so after an idle gap past the reset the start is that
    /// request's upstream receipt, which falls just after the `read_at` of the selection that sent it, and a test on
    /// the start would clear that entry again at the next read.
    pub fn slow_down_in_force(
        &self,
        pool: &PoolRow,
        account_id: &str,
        now: i64,
    ) -> Option<&SlowDownState> {
        slow_down(pool)
            .then(|| self.slow_down_state(&pool.id, account_id))
            .flatten()
            .filter(|entry| !self.slow_down_stale(account_id, entry, now))
    }

    /// The speed the demand divides the account's pins' burn by on `pool` at `now`: the realized speed of the entry in
    /// force, and 1 where none is, as for a stale entry.
    pub(crate) fn slow_down_speed(&self, pool: &PoolRow, account_id: &str, now: i64) -> f64 {
        self.slow_down_in_force(pool, account_id, now)
            .map_or(1.0, |entry| entry.speed)
    }

    /// The pace under `key` as the pin row spells it, with no resolution applied.
    pub fn pin_pace(&self, key: &PinKey) -> Option<&PinPace> {
        self.pin_paces.get(key)
    }

    /// Folds an arrival into the pin's cycle, the mean of its last gaps: the gap since the last dispatch moves the
    /// cycle by `1 / min(gaps + 1, CYCLE_GAPS)` toward itself, so the first gap is taken whole, the first gaps read
    /// their plain mean and every later one moves it by an eighth, and the cycle tracks a change of pace within eight
    /// arrivals. A gap of `average_ms` or longer is a pause that folds nothing and leaves the cycle and its count
    /// standing: a long think, a main agent waiting on its subagents or an idle session says nothing of the pace the
    /// session runs at, and a hold sized from such a gap would hold the resumed session at the cap while the
    /// water-filling counts it almost unslowed. The arrival still becomes the last dispatch, so the next gap is
    /// measured from it. An arrival at or before the last dispatch folds nothing: a re-selection of the same request
    /// (after a failover or a refused hold) carries the arrival already folded, whose gap of zero would drag the cycle
    /// toward zero, a request queued behind a later one has no gap to give, and an arrival before a standing deadline,
    /// which a hold made the last dispatch, rejoins the deadline. The pin's first arrival starts its pace with no gap.
    pub fn fold_pace(&mut self, key: &PinKey, received_at: i64, average_ms: i64) {
        let Some(pace) = self.pin_paces.get_mut(key) else {
            self.pin_paces.insert(
                key.clone(),
                PinPace {
                    dispatched_at: received_at,
                    cycle_ms: None,
                    gaps: 0,
                    deadline: None,
                },
            );
            return;
        };
        if received_at <= pace.dispatched_at {
            return;
        }
        let gap = received_at - pace.dispatched_at;
        pace.dispatched_at = received_at;
        if gap >= average_ms {
            return;
        }
        let gap = gap as f64;
        let n = f64::from(pace.gaps.min(CYCLE_GAPS - 1) + 1);
        pace.cycle_ms = Some(match pace.cycle_ms {
            None => gap,
            Some(cycle) => cycle + (gap - cycle) / n,
        });
        pace.gaps = (pace.gaps + 1).min(CYCLE_GAPS);
    }

    /// Ends the pace and the last request under `key` with its pin's session: a fresh placement under the key starts
    /// with neither.
    pub(crate) fn drop_pace(&mut self, key: &PinKey) {
        self.pin_paces.remove(key);
        self.last_requests.remove(key);
    }

    /// The newest turn that ended on the pin under `key` as the pin row spells it, `None` before the first since the
    /// router started.
    pub(crate) fn last_request(&self, key: &PinKey) -> Option<LastRequest> {
        self.last_requests.get(key).copied()
    }

    /// Keeps `reading` as the newest turn that ended on the pin under `key`.
    pub(crate) fn note_last_request(&mut self, key: &PinKey, reading: LastRequest) {
        self.last_requests.insert(key.clone(), reading);
    }

    /// A hold answered for a request of the pin under `key` dispatches the request at its end, so the wait never lands
    /// in the pin's next gap. A later dispatch already standing stays. Nothing for a key with no pace.
    pub(crate) fn pace_held_until(&mut self, key: &PinKey, until: i64) {
        if let Some(pace) = self.pin_paces.get_mut(key) {
            pace.dispatched_at = pace.dispatched_at.max(until);
        }
    }

    /// The slow-down hold's deadline stands on the pin under `key`, which the pin's next requests rejoin until it
    /// passes or the account's 5-hour window resets (`drop_slow_down_deadlines`), and the request is dispatched there.
    /// Nothing for a key with no pace.
    pub(crate) fn stand_slow_down_deadline(&mut self, key: &PinKey, until: i64) {
        if let Some(pace) = self.pin_paces.get_mut(key) {
            pace.deadline = Some(until);
        }
        self.pace_held_until(key, until);
    }

    /// Drops the slow-down deadline of each pin on the account where a passed 5-hour reset clears its entry, by the
    /// selection that replaces the entry or the purge tick that removes it: each was sized under the old window, so
    /// each pin's next request is read afresh. A former pool's pins go too, since no selection holds them on this
    /// account. Each pace keeps its last dispatch: the request a deadline held still dispatches at that instant, since
    /// the relay's hold is already answered, so the pin's next gap measures from it.
    fn drop_slow_down_deadlines(&mut self, account_id: &str) {
        for key in self.pins_by_account.get(account_id).into_iter().flatten() {
            if let Some(pace) = self.pin_paces.get_mut(key) {
                pace.deadline = None;
            }
        }
    }

    /// A landing that finds a mark replaces it, since the earlier request's entry is on an account the pin left.
    pub(crate) fn mark_head(&mut self, key: &PinKey, request_id: &str, attempt: u32, at: i64) {
        self.head_marks.insert(
            key.clone(),
            HeadMark {
                request_id: request_id.to_string(),
                attempt,
                at,
            },
        );
    }

    /// The mark under `key` as the pin row spells it, with no resolution applied.
    pub fn head_mark(&self, key: &PinKey) -> Option<&HeadMark> {
        self.head_marks.get(key)
    }

    /// Clears the mark naming `request_id` at `attempt`, or at any attempt under `None`, wherever it stands: at most
    /// one, since a landing replaces the mark. A `Head` report names its leg's attempt, so an earlier leg's report
    /// delivered late never clears the mark a failover's landing set for the same request, while `Ended` names none
    /// and clears whatever the request left.
    pub(crate) fn clear_head_mark(&mut self, request_id: &str, attempt: Option<u32>) -> bool {
        let before = self.head_marks.len();
        self.head_marks.retain(|_, mark| {
            !(mark.request_id == request_id
                && attempt.is_none_or(|attempt| mark.attempt == attempt))
        });
        self.head_marks.len() != before
    }

    /// Clears the mark under `key`, the renewal's and the release's backstop for a report the closed queue refused.
    pub(crate) fn clear_head_mark_of(&mut self, key: &PinKey) -> bool {
        self.head_marks.remove(key).is_some()
    }

    /// Set by the task at spawn from its config, and by a test that prices a round through its own tables.
    pub fn set_rates(&mut self, rates: BurnRates) {
        self.rates = rates;
    }

    /// Set by the task from the ledger's `Report::Accounting`, and by a test that selects under a degraded ledger.
    pub fn set_accounting_degraded(&mut self, degraded: bool) {
        self.accounting_degraded = degraded;
    }

    pub(crate) fn accounting_degraded(&self) -> bool {
        self.accounting_degraded
    }

    /// The shared affinity map: the same one the handle's `ConversationLookup` reads without a command round
    /// trip, so a report the writer just applied is visible to the very next request.
    pub fn affinity(&self) -> Arc<RwLock<AffinityMap>> {
        self.affinity.clone()
    }

    /// The member's spend rows, one per period the ledger reported, the day's before the month's.
    pub fn member_spends_of(
        &self,
        pool_id: &str,
        account_id: &str,
    ) -> impl Iterator<Item = &MemberSpend> {
        let (day, month) = if self.member_spend.is_empty() {
            (None, None)
        } else {
            let mut key = (
                pool_id.to_string(),
                account_id.to_string(),
                BudgetPeriod::Day,
            );
            let day = self.member_spend.get(&key);
            key.2 = BudgetPeriod::Month;
            (day, self.member_spend.get(&key))
        };
        day.into_iter().chain(month)
    }

    /// The member's spend rows, each only while the snapshot's member still carries a budget over its period:
    /// between a budget's removal and the next report, a stored row of that period is left out here instead of
    /// the analytics reading a figure that no longer applies.
    pub fn member_spends_live(
        &self,
        snapshot: &RegistrySnapshot,
        pool_id: &str,
        account_id: &str,
    ) -> Vec<&MemberSpend> {
        self.member_spends_of(pool_id, account_id)
            .filter(|row| member_spend_matches(snapshot, pool_id, account_id, row.period))
            .collect()
    }

    /// Replaces the named members' rows, keeping one only while the snapshot's member still carries a budget
    /// over the period the row was summed over: removing that budget retires the old spend at once.
    pub fn record_member_spend(&mut self, snapshot: &RegistrySnapshot, rows: Vec<MemberSpend>) {
        for row in rows {
            let key = (row.pool_id.clone(), row.account_id.clone(), row.period);
            if member_spend_matches(snapshot, &row.pool_id, &row.account_id, row.period) {
                self.member_spend.insert(key, row);
            } else {
                self.member_spend.remove(&key);
            }
        }
    }

    /// The pins of `account_id` that `keep` admits, each priced in `unit` through the state's tables and decayed to
    /// `now`, and the sum over the priced pins. `keep` is the account's current pool, built by the caller from the
    /// snapshot this state does not hold, so a pin a former pool left on the account is outside the round. Under
    /// `WindowShare` a burn is the subscription cost model's anchor share of `window` per second, and on a model week
    /// the Pro-week figure through the 7-day row, since no caller asks for the week's own share. Under `Usd` the pin's
    /// fast usage and the usage of the client's own classifier calls count beside its row's copy, as
    /// `BurnRates::price_pin` sums them, whatever `window` names. `None` for a pin burning a type its row cannot price.
    pub fn burn_of(
        &self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        unit: BurnUnit,
        window: &str,
        now: i64,
        window_ms: i64,
    ) -> (Vec<(PinRow, Option<f64>)>, f64) {
        let pins: Vec<(PinRow, Option<f64>)> = self
            .pins_on(account_id, keep)
            .into_iter()
            .map(|p| {
                // Every type decays by the same factor, so decaying the price equals pricing the decayed rates.
                // The pin's last prompt selects the set, so a long-prompt pin ranks at the rates it burns, and a
                // pin never renewed with usage carries zero and prices at the standard rates.
                let burn = self
                    .rates
                    .price_pin(unit, p, window)
                    .map(|priced| burn_decayed(priced, p.burn_at, now, window_ms));
                (p.clone(), burn)
            })
            .collect();
        let sum = pins.iter().filter_map(|(_, burn)| *burn).sum();
        (pins, sum)
    }

    /// The account's burn per plan window in share per second: the kept pins not named by a live reservation (the
    /// pool's keep leaves a pin whose agent ended out), each `share.rate` of its plain average on `tier` at `now`
    /// decayed with `average_ms`, plus the live reservations' `burn`. A window a pin's model does not draw is absent,
    /// an unpriced pin adds nothing.
    pub fn burn_shares(
        &self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        tier: &str,
        now: i64,
        average_ms: i64,
    ) -> BTreeMap<String, f64> {
        self.shares(account_id, keep, &|_| true, tier, now, average_ms, 1.0)
    }

    /// The twin of `burn_shares` that the slow-down's readers take: the kept pins' sum on every window over `speed`,
    /// the account's realized speed, and the live reservations' `burn` undivided, since a booking is a fresh session's
    /// prior or a moving pin's figure, neither of them slowed on the account yet. `keep` decides which of the account's
    /// rows count, as `pin_rates` reads it.
    pub fn demand_shares(
        &self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        tier: &str,
        now: i64,
        average_ms: i64,
        speed: f64,
    ) -> BTreeMap<String, f64> {
        self.shares(account_id, keep, &|_| true, tier, now, average_ms, speed)
    }

    /// `demand_shares`, and beside it the same sums with every pin whose model draws a model week and every live
    /// booking whose model draws one left out: the burn Pace subtracts beside a Fable reservation, which stands for
    /// those pins and bookings alone. One pass over the pins fills both, and each map takes its additions in the order
    /// its own pass would, so the floating-point sums match a pass per map.
    pub(crate) fn demand_shares_and_off_model_weeks(
        &self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        tier: &str,
        now: i64,
        average_ms: i64,
        speed: f64,
    ) -> (BTreeMap<String, f64>, BTreeMap<String, f64>) {
        let mut demand = BTreeMap::new();
        let mut off_model_weeks = BTreeMap::new();
        self.pin_rates(
            account_id,
            keep,
            tier,
            now,
            average_ms,
            &mut |window, _, rate, draws_week| {
                *demand.entry(window.to_string()).or_insert(0.0) += rate;
                if !draws_week {
                    *off_model_weeks.entry(window.to_string()).or_insert(0.0) += rate;
                }
            },
        );
        for share in demand.values_mut().chain(off_model_weeks.values_mut()) {
            *share /= speed;
        }
        // As in `shares`: a booking made before a poll dropped a window still names it.
        for reservation in self.live_bookings(account_id) {
            let draws_week = model_week(&reservation.model).is_some();
            for (window, burn) in reservation
                .burn
                .iter()
                .filter(|(window, _)| self.has_window(account_id, window))
            {
                *demand.entry(window.clone()).or_insert(0.0) += burn;
                if !draws_week {
                    *off_model_weeks.entry(window.clone()).or_insert(0.0) += burn;
                }
            }
        }
        (demand, off_model_weeks)
    }

    /// Adds `share` to the clock hour of `at` in the account's record of `window` for the holder of `incarnation`,
    /// where a record of another holder is replaced, and answers the hour's row to write.
    pub(crate) fn add_week_hour(
        &mut self,
        account_id: &str,
        incarnation: u64,
        window: &str,
        at: i64,
        share: f64,
    ) -> ModelWeekHourRow {
        let record = self
            .model_week_hours
            .entry((account_id.to_string(), window.to_string()))
            .or_default();
        if record.incarnation != incarnation {
            *record = WeekHours {
                incarnation,
                hours: BTreeMap::new(),
            };
        }
        let hour = hour_of(at);
        let sum = record.hours.entry(hour).or_insert(0.0);
        *sum += share;
        ModelWeekHourRow {
            account_id: account_id.to_string(),
            incarnation,
            window: window.to_string(),
            hour,
            share: *sum,
        }
    }

    /// The strongest clock hour of the account's record of `window` for the holder of `incarnation` among the hours
    /// that end after `since`, in share of the week per hour, the running hour at its sum so far. 0 with none.
    pub(crate) fn week_peak(
        &self,
        account_id: &str,
        incarnation: u64,
        window: &str,
        since: f64,
    ) -> f64 {
        self.model_week_hours
            .get(&(account_id.to_string(), window.to_string()))
            .filter(|record| record.incarnation == incarnation)
            .into_iter()
            .flat_map(|record| &record.hours)
            .filter(|(hour, _)| ((*hour + 1) * HOUR_MS) as f64 > since)
            .map(|(_, share)| *share)
            .fold(0.0, f64::max)
    }

    /// The account's rates as `shares` sums them, each over `[now, horizon(window))` as the band weighs it, for the
    /// windows `horizon` names: each kept pin's at its own regime's segments, the pins' sum over `speed`, then each
    /// live booking's undivided at its own regime's segments, its plain rate read under the band of its `booked_at`,
    /// since its `burn` was priced there. An unpriced pin adds nothing. `keep` decides which of the account's rows
    /// count, as `pin_rates` reads it.
    #[allow(clippy::too_many_arguments)]
    pub fn banded_shares(
        &self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        tier: &str,
        now: i64,
        average_ms: i64,
        speed: f64,
        horizon: &dyn Fn(&str) -> Option<i64>,
    ) -> BTreeMap<String, Banded> {
        // `Banded::of` is linear in the rate, so the pins of one regime on a window sum first and the span is cut once
        // per regime and window, which keeps the ledger's day walk off the per-pin path.
        let mut rates: Vec<(&'static str, Option<&str>, f64)> = Vec::new();
        self.pin_rates(
            account_id,
            keep,
            tier,
            now,
            average_ms,
            &mut |window, entrypoint, rate, _| match rates
                .iter_mut()
                .find(|(w, e, _)| *w == window && *e == entrypoint)
            {
                Some((_, _, sum)) => *sum += rate,
                None => rates.push((window, entrypoint, rate)),
            },
        );
        let mut banded: BTreeMap<String, Banded> = BTreeMap::new();
        for (window, entrypoint, rate) in rates {
            let Some(to) = horizon(window) else {
                continue;
            };
            let piece = Banded::of(rate, &self.share.band_segments(window, entrypoint, now, to));
            let sum = banded.entry(window.to_string()).or_default();
            *sum = sum.plus(&piece);
        }
        for sum in banded.values_mut() {
            *sum = sum.divided(speed);
        }
        for reservation in self.live_bookings(account_id) {
            let entrypoint = reservation.entrypoint.as_deref();
            // As in `shares`: a booking made before a poll dropped a window still names it.
            for (window, burn) in reservation
                .burn
                .iter()
                .filter(|(window, _)| self.has_window(account_id, window))
            {
                let Some(to) = horizon(window) else {
                    continue;
                };
                let piece = Banded::read_at(
                    *burn,
                    self.share
                        .band_weight_at(window, entrypoint, reservation.booked_at),
                    &self.share.band_segments(window, entrypoint, now, to),
                );
                let sum = banded.entry(window.clone()).or_default();
                *sum = sum.plus(&piece);
            }
        }
        banded
    }

    /// `booked` decides which of the account's live bookings count, as `keep` does for its pins.
    #[allow(clippy::too_many_arguments)]
    fn shares(
        &self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        booked: &dyn Fn(&Reservation) -> bool,
        tier: &str,
        now: i64,
        average_ms: i64,
        speed: f64,
    ) -> BTreeMap<String, f64> {
        let mut shares = BTreeMap::new();
        self.pin_rates(
            account_id,
            keep,
            tier,
            now,
            average_ms,
            &mut |window, _, rate, _| {
                *shares.entry(window.to_string()).or_insert(0.0) += rate;
            },
        );
        for share in shares.values_mut() {
            *share /= speed;
        }
        // A booking made before a poll dropped a window still names it, and the account no longer has it.
        for reservation in self.live_bookings(account_id).filter(|r| booked(r)) {
            for (window, burn) in reservation
                .burn
                .iter()
                .filter(|(window, _)| self.has_window(account_id, window))
            {
                *shares.entry(window.clone()).or_insert(0.0) += burn;
            }
        }
        shares
    }

    /// Folds `add` over each kept pin's decayed rate at `now` on every plan window its model draws that the account's
    /// set has, with the pin's entrypoint and whether its model draws a model week, in the order of the account's key
    /// set, so every fold over it names the set's windows alone. A priced pin alone reaches `add`. `keep` decides which
    /// rows count, beside the skip of a row a live booking names, with no idle test: a row idle past the TTL stands
    /// until its placement replaces it or the purge takes it, and a placement's own reads leave the request's own row
    /// out through `keep`.
    fn pin_rates<'a>(
        &'a self,
        account_id: &str,
        keep: &dyn Fn(&PinRow) -> bool,
        tier: &str,
        now: i64,
        average_ms: i64,
        add: &mut dyn FnMut(&'static str, Option<&'a str>, f64, bool),
    ) {
        // A pin a live booking on this account names counts through the booking's burn alone, so a moved pin counts
        // once while its move is in flight. The booking is matched on the account and the pin row, never on the key
        // across accounts: a booking a request still in flight on the source holds there must not hide the live
        // row another request of the session moved onto the destination.
        let reserved: HashSet<(&str, &str, &str, &str)> = self
            .live_bookings(account_id)
            .filter_map(|reservation| reservation.pin.as_ref().map(PinKey::parts))
            .collect();
        for pin in self.account_pins(account_id).filter(|pin| keep(pin)) {
            if reserved.contains(&pin.key_parts()) {
                continue;
            }
            let draws_week = model_week(&pin.model).is_some();
            for window in self.plan_windows_held(account_id, &pin.model) {
                // The plain average, since the banded copy weighs past renewals' bands and the rate reads the band
                // of now. Every type decays by one factor, so decaying the share equals pricing the decayed rates.
                if let Some(rate) = self.share.rate(
                    window,
                    pin.entrypoint.as_deref(),
                    tier,
                    &pin.model,
                    &pin.burn,
                    now,
                ) {
                    add(
                        window,
                        pin.entrypoint.as_deref(),
                        burn_decayed(rate, pin.burn_at, now, average_ms),
                        draws_week,
                    );
                }
            }
        }
    }

    fn live_bookings<'a>(&'a self, account_id: &'a str) -> impl Iterator<Item = &'a Reservation> {
        self.reservations
            .values()
            .filter(move |reservation| reservation.account_id == account_id)
    }

    /// The rows of `account_id`'s keys in `pins_by_account`, in the set's order.
    fn account_pins(&self, account_id: &str) -> impl Iterator<Item = &PinRow> {
        self.pins_by_account
            .get(account_id)
            .into_iter()
            .flatten()
            .map(|key| {
                self.pins
                    .get(key)
                    .expect("each key of an account's set names a held pin")
            })
    }

    /// Whether the pin under the key carries a standing mark: `marked_at` set and `marked_on` its current account.
    pub fn shed_marked(&self, key: &PinKey) -> bool {
        self.pin(key).is_some_and(mark_holds)
    }

    /// The pins on `account_id` that `keep` admits, in key order.
    pub fn pins_on(&self, account_id: &str, keep: &dyn Fn(&PinRow) -> bool) -> Vec<&PinRow> {
        let mut pins: Vec<&PinRow> = self.account_pins(account_id).filter(|p| keep(p)).collect();
        pins.sort_by(|a, b| a.key_parts().cmp(&b.key_parts()));
        pins
    }

    /// Marks the pin under the key on the account it sits on, at `at`, for the trigger's `window` and the `source` that
    /// fired its round, and answers the row as marked for the write.
    pub(crate) fn mark_pin(
        &mut self,
        key: &PinKey,
        at: i64,
        window: &str,
        source: MarkSource,
    ) -> Option<PinRow> {
        let pin = self.pins.get_mut(key)?;
        pin.mark = Some(PinMark {
            at,
            on: pin.account_id.clone(),
            window: window.to_string(),
            source: Some(source),
        });
        Some(pin.clone())
    }

    /// Clears the mark of the pin under the key and answers the row as cleared for the write.
    pub(crate) fn clear_mark(&mut self, key: &PinKey) -> Option<PinRow> {
        let pin = self.pins.get_mut(key)?;
        pin.mark = None;
        Some(pin.clone())
    }

    /// When `pool_id`'s latest round on the account ran.
    pub fn last_shed(&self, pool_id: &str, account_id: &str) -> Option<i64> {
        self.shed_rounds
            .get(&(pool_id.to_string(), account_id.to_string()))
            .copied()
    }

    /// Writes the pool's round on the account at `at`.
    pub(crate) fn record_shed(&mut self, pool_id: &str, account_id: &str, at: i64) {
        self.shed_rounds
            .insert((pool_id.to_string(), account_id.to_string()), at);
    }

    /// When `window` of the projection test first read over the ceiling on the account under `pool_id`, `None` while it
    /// reads at or under the ceiling or no selection has read it.
    pub fn projection_over_since(
        &self,
        pool_id: &str,
        account_id: &str,
        window: &str,
    ) -> Option<i64> {
        self.projection_over
            .get(&(
                pool_id.to_string(),
                account_id.to_string(),
                window.to_string(),
            ))
            .map(|(since, _)| *since)
    }

    /// Sets the stamp at the first reading over the ceiling under the reading's `reset`, clears it at a reading at or
    /// under, and restarts it at `now` under the new reset where the reset differs from the stamp's by `HOUR_MS` or
    /// more in either direction, or where a 5-hour reading names none and the stamp's reset has passed. It leaves the
    /// stamp alone otherwise: a smaller move keeps the stamp and its reset, a reading that names none beside a stamp
    /// that names none keeps it, and a stamp that names none adopts the reading's reset, since a first reset is no
    /// move.
    pub fn note_projection(
        &mut self,
        pool_id: &str,
        account_id: &str,
        window: &str,
        over: bool,
        reset: Option<i64>,
        now: i64,
    ) {
        let key = (
            pool_id.to_string(),
            account_id.to_string(),
            window.to_string(),
        );
        if !over {
            self.projection_over.remove(&key);
            return;
        }
        let (since, stamped) = self.projection_over.entry(key).or_insert((now, reset));
        // A stamp belongs to the window whose reset it was set under: a quiet account's stamp from before the reset
        // would fire the new window's first reading over the ceiling at once. The upstream's reset drifts by minutes
        // inside one window, so only an hour's move opens a new one.
        let restart = match (*stamped, reset) {
            (Some(stamped), Some(reset)) => (reset - stamped).abs() >= HOUR_MS,
            // A 5-hour window past its reset names none until a sample follows, and the window the stamp was set under
            // ended there.
            (Some(stamped), None) => window == FIVE_HOUR && stamped <= now,
            (None, _) => false,
        };
        if restart {
            *since = now;
            *stamped = reset;
        } else if stamped.is_none() {
            *stamped = reset;
        }
    }

    /// When the Fable reservation's test first read the account's 7-day room under its reservation on `pool_id`,
    /// `None` while it reads the room at or above the reservation or no selection has read it.
    pub(crate) fn reservation_over_since(&self, pool_id: &str, account_id: &str) -> Option<i64> {
        self.reservation_over
            .get(&(pool_id.to_string(), account_id.to_string()))
            .copied()
    }

    /// Sets the reservation's stamp at the first reading under the reservation and clears it at a reading that is
    /// not. A 7-day reset refunds the room, so the reading after it clears the stamp and no reset is kept beside it.
    pub(crate) fn note_reservation(
        &mut self,
        pool_id: &str,
        account_id: &str,
        over: bool,
        now: i64,
    ) {
        let key = (pool_id.to_string(), account_id.to_string());
        if over {
            self.reservation_over.entry(key).or_insert(now);
        } else {
            self.reservation_over.remove(&key);
        }
    }

    /// A late failure from account A must not remove a newer pin on account B, so both have to match. Answers the row
    /// the invalidation took, whose figures the failover's landing reads, `None` when nothing matched.
    pub fn invalidate_pin(&mut self, pin: &PinRef, account_id: &str) -> Option<PinRow> {
        let key = pin.key();
        let key = self.canonical_key(&key);
        // A session that holds account state keeps its pin through the failover: the retry's selection reads the row
        // and places a request that carries no conversation for itself.
        let matches = self.pins.get(&*key).is_some_and(|p| {
            p.epoch == pin.epoch && p.account_id == account_id && !p.account_bound()
        });
        if matches {
            self.take_pin(&key)
        } else {
            None
        }
    }

    /// Records the resolution and moves every pin and every model cooldown keyed on `spelling` to `dated_id`
    /// in one step, so nothing selects between the two halves: two rows that meet merge as the store merges
    /// them (the later cooldown deadline wins, the pin with the newer `last_used_at` wins). The pairs' facts, the
    /// pins' open observations and the lapsed agents' records move with them, where the newer fact and the later
    /// record stand, the dated id's own on a tie, and a record whose dated key holds a pin lands nowhere. The rekey
    /// carries the deletes under the old key, the upserts under the new one, and the resolution row itself.
    ///
    /// The rows here are found and moved by their raw stored key rather than through `pin`/`cooldown`'s own
    /// canonicalizing lookups: those rows were written under the literal `spelling` before this resolution
    /// existed, so only a raw key finds them. A spelling re-pointed to a newer dated id moves only the rows
    /// still keyed on the literal spelling; rows already moved under the previous dated id stay there, since
    /// a new snapshot is a new model.
    ///
    /// The answer holds the rows that lost a merge too, each leaving with its mark, so the caller clears the marks
    /// that stood on them as a release does.
    pub(crate) fn rekey(
        &mut self,
        spelling: &str,
        dated_id: &str,
        at: i64,
    ) -> (RekeyWrite, Vec<PinRow>) {
        let empty = |dated_id: &str| RekeyWrite {
            resolution: ResolutionRow {
                spelling: spelling.to_string(),
                dated_id: dated_id.to_string(),
                resolved_at: at,
            },
            delete_pins: Vec::new(),
            upsert_pins: Vec::new(),
            delete_cooldowns: Vec::new(),
            upsert_cooldowns: Vec::new(),
            delete_bindings: Vec::new(),
            upsert_bindings: Vec::new(),
            delete_lapsed_agents: Vec::new(),
            upsert_lapsed_agents: Vec::new(),
        };
        let mut merged_away = Vec::new();
        if let Some(current) = self.resolutions.get(spelling) {
            // A caller whose own bookkeeping of the last move it saw was lost (its future dropped between
            // this state moving and its own record of the move landing) can resubmit a snapshot older than
            // what already stands. Walking pins and cooldowns back to it would be a real regression, so the
            // move is ignored and the mapping is reasserted as it already stands.
            if snapshot_date(dated_id) <= snapshot_date(current) {
                return (empty(current), merged_away);
            }
        }
        let mut rekey = empty(dated_id);
        self.resolutions
            .insert(spelling.to_string(), dated_id.to_string());
        self.affinity
            .write()
            .expect("affinity lock poisoned")
            .learn_resolution(spelling, dated_id);

        let moved_pins: Vec<PinRow> = self
            .pins
            .values()
            .filter(|p| p.model == spelling)
            .cloned()
            .collect();
        for pin in moved_pins {
            let spelled = pin.key();
            // The pin keeps its epoch under the dated id, so a renewal it had still fences its release there, and
            // its flag and its fast and unmetered usage move with it. Its ended agent stays ended there too, since a
            // resolution is no new request from that agent. Its mark and its memory are taken ahead of `take_pin`,
            // which drops them: the mark, the open observation and the stamp count live as long as their row, so a
            // `Head` report, the row's first answer with usage and a renewal's compare still find them under the
            // dated id.
            let mark = self.head_marks.remove(&spelled);
            let memory = self.pin_memory.remove(&spelled);
            self.take_pin(&spelled);
            // The pace and the last request follow the row the merge keeps, so the session's cycle reads on under the
            // dated id.
            let pace = self.pin_paces.remove(&spelled);
            let last_request = self.last_requests.remove(&spelled);
            rekey.delete_pins.push(spelled);
            let dated_key = PinKey {
                model: dated_id.to_string(),
                ..pin.key()
            };
            let keep_existing = self
                .pins
                .get(&dated_key)
                .is_some_and(|existing| existing.last_used_at >= pin.last_used_at);
            if keep_existing {
                merged_away.push(pin);
            } else {
                // A dated row this one replaces leaves with its own mark and its own observation.
                if let Some(replaced) = self.take_pin(&dated_key) {
                    merged_away.push(replaced);
                }
                if let Some(pace) = pace {
                    self.pin_paces.insert(dated_key.clone(), pace);
                }
                if let Some(last_request) = last_request {
                    self.last_requests.insert(dated_key.clone(), last_request);
                }
                if let Some(mark) = mark {
                    self.head_marks.insert(dated_key.clone(), mark);
                }
                if let Some(memory) = memory {
                    self.pin_memory.insert(dated_key.clone(), memory);
                }
                // A placement takes a lapsed agent's record with its pin's write, so a record left beside the moved pin
                // would outlive the pin with an older burn and older sums.
                if self.lapsed_agents.remove(&dated_key).is_some() {
                    rekey.delete_lapsed_agents.push(dated_key.clone());
                }
                let moved = PinRow {
                    model: dated_id.to_string(),
                    lane: relaned(&pin.lane, spelling, dated_id),
                    ..pin
                };
                self.insert_pin(dated_key.clone(), moved.clone());
                rekey.upsert_pins.push(moved);
            }
        }
        // A turn end names its pin by key, so the key follows the row under the dated id, or `latest_turn_end` would
        // find no pin there. The account and the incarnation stay the turn's own.
        for end in self.turn_ends.values_mut() {
            if end.key.model == spelling {
                end.key.model = dated_id.to_string();
            }
        }
        // A lapsed agent's return selects under the dated key, so a record left under the spelling would hand on no
        // burn, no sums and no bind. One whose dated key holds a pin lands nowhere, since the agent's pin stands.
        let moved_records: Vec<(PinKey, LapsedAgentRow)> = self
            .lapsed_agents
            .extract_if(|_, record| record.model == spelling)
            .collect();
        for (spelled, record) in moved_records {
            rekey.delete_lapsed_agents.push(spelled);
            let moved = LapsedAgentRow {
                model: dated_id.to_string(),
                ..record
            };
            let dated_key = moved.key();
            let stands = self.pins.contains_key(&dated_key)
                || self
                    .lapsed_agents
                    .get(&dated_key)
                    .is_some_and(|held| held.last_used_at >= moved.last_used_at);
            if !stands {
                self.lapsed_agents.insert(dated_key, moved.clone());
                rekey.upsert_lapsed_agents.push(moved);
            }
        }
        // A booking names its pin by key, and the suppression in `burn_shares` matches that key against the live
        // row, so the reference follows the row under the dated id or the pin would count beside its booking. The
        // booking's own model follows the same way, with or without a pin, so `demand_shares_and_off_model_weeks`
        // reads a booking and its pin under one id.
        for reservation in self.reservations.values_mut() {
            if let Some(pin) = reservation.pin.as_mut().filter(|pin| pin.model == spelling) {
                pin.model = dated_id.to_string();
            }
            if reservation.model == spelling {
                reservation.model = dated_id.to_string();
            }
        }

        let old_scope = CooldownScope::Model(spelling.to_string());
        let new_scope = CooldownScope::Model(dated_id.to_string());
        let moved_cooldowns: Vec<CooldownRow> = self
            .cooldowns
            .values()
            .filter(|c| c.scope == old_scope)
            .cloned()
            .collect();
        for row in moved_cooldowns {
            self.cooldowns
                .remove(&(row.account_id.clone(), row.scope.clone()));
            rekey
                .delete_cooldowns
                .push((row.account_id.clone(), row.scope.clone()));
            let moved = CooldownRow {
                scope: new_scope.clone(),
                ..row
            };
            let (changed, merged) = self.record_cooldown(moved);
            if changed {
                rekey.upsert_cooldowns.push(merged.clone());
            }
        }

        // `bound` is asked under the pin's model, the dated id from here on, so a fact left under the spelling would
        // price no drop until the pair's next observed move.
        if let Some(spelled) = self.thinking_bindings.remove(spelling) {
            for ((account_a, account_b), fact) in spelled {
                rekey.delete_bindings.push((
                    spelling.to_string(),
                    account_a.clone(),
                    account_b.clone(),
                ));
                let pair = (account_a, account_b);
                let stands = self
                    .thinking_bindings
                    .get(dated_id)
                    .and_then(|dated| dated.get(&pair))
                    .is_some_and(|held| held.observed_at >= fact.observed_at);
                if !stands {
                    rekey.upsert_bindings.push(self.learn_binding(
                        dated_id,
                        (&pair.0, fact.incarnation_a),
                        (&pair.1, fact.incarnation_b),
                        fact.binding,
                        fact.observed_at,
                    ));
                }
            }
        }
        (rekey, merged_away)
    }

    pub fn pins(&self) -> Vec<PinRow> {
        let mut v: Vec<_> = self.pins.values().cloned().collect();
        v.sort_by(|a, b| a.key_parts().cmp(&b.key_parts()));
        v
    }

    /// Every pin's key id, in no order: the per-pool count reads these and skips the clone and sort `pins()` pays.
    pub(crate) fn pin_key_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.pins.values().map(|p| p.key_id.as_str())
    }

    /// Every pin, in no order: a reader that keeps a few rows clones those alone and skips the clone and sort `pins()`
    /// pays.
    pub(crate) fn pin_rows(&self) -> impl Iterator<Item = &PinRow> + '_ {
        self.pins.values()
    }

    /// Every pin of one key, session and model, under any agent: the cohort-aware hold's own lookup, which
    /// runs per held selection and so skips the clone and sort a listing pays for in `pins()`.
    pub(crate) fn session_pins<'a>(
        &'a self,
        key_id: &'a str,
        session_id: &'a str,
        model: &'a str,
    ) -> impl Iterator<Item = &'a PinRow> {
        self.pins
            .values()
            .filter(move |p| p.key_id == key_id && p.session_id == session_id && p.model == model)
    }

    /// The session's newest pin under one key and agent whatever the model, the row that says where the session's
    /// previous request landed, `None` for a session with no row. A pin only auxiliary requests use is left out, so
    /// an auxiliary call that landed elsewhere is never the previous landing. Rows used at one instant answer the
    /// later placement, then the row under `model`, the request's own, then the greater model id, so the answer never
    /// rests on the map's order.
    pub(crate) fn session_latest_pin(
        &self,
        key_id: &str,
        session_id: &str,
        agent_id: &str,
        model: &str,
    ) -> Option<&PinRow> {
        let own = self.canonical(model);
        self.pins
            .values()
            .filter(|p| {
                p.key_id == key_id
                    && p.session_id == session_id
                    && p.agent_id == agent_id
                    && !p.auxiliary_only
            })
            .max_by_key(|&p| {
                (
                    p.last_used_at,
                    p.created_at,
                    p.model == own,
                    p.model.as_str(),
                )
            })
    }

    /// Records that a client turn under `key` ended now on `account_id` under `incarnation`, the turn
    /// `latest_turn_pin` answers. The account is kept beside the key, since a move of the pin before the classifier
    /// call that judges the turn leaves the pin answering its new account.
    pub(crate) fn note_turn_end(&mut self, key: &PinKey, account_id: &str, incarnation: u64) {
        self.turn_ends.insert(
            (key.key_id.clone(), key.session_id.clone()),
            TurnEnd {
                key: key.clone(),
                account_id: account_id.to_string(),
                incarnation,
            },
        );
    }

    /// The session's last recorded turn end under one key (`note_turn_end`), while its pin stands and is not only
    /// auxiliary calls', the reading `latest_turn_pin` takes ahead of the pins' stamps.
    pub(crate) fn latest_turn_end(&self, key_id: &str, session_id: &str) -> Option<&TurnEnd> {
        self.turn_ends
            .get(&(key_id.to_string(), session_id.to_string()))
            .filter(|end| self.pins.get(&end.key).is_some_and(|p| !p.auxiliary_only))
    }

    /// The session's pin whose turn ended last under one key, any agent and model: the pin the last client stream's
    /// end renewed (`latest_turn_end`), else the pin with the greatest `last_used_at` among the session's pins that
    /// are not `auxiliary_only`, a stamp a stream's end moves too, so a restart or a session whose first turn has not
    /// ended still reads a turn. A pin only auxiliary calls use is left out, since no turn ran on it. Rows stamped at
    /// one instant answer the later placement, then the greater agent and model ids, so the answer never rests on the
    /// map's order.
    pub(crate) fn latest_turn_pin(&self, key_id: &str, session_id: &str) -> Option<&PinRow> {
        self.latest_turn_end(key_id, session_id)
            .and_then(|end| self.pins.get(&end.key))
            .or_else(|| {
                self.pins
                    .values()
                    .filter(|p| {
                        p.key_id == key_id && p.session_id == session_id && !p.auxiliary_only
                    })
                    .max_by_key(|&p| {
                        (
                            p.last_used_at,
                            p.created_at,
                            p.agent_id.as_str(),
                            p.model.as_str(),
                        )
                    })
            })
    }

    /// Folds a classifier call's usage into the classifier copy of `judged`, the pin the call's selection named, where
    /// that pin still stands under its epoch on `ran_on`, the account and incarnation the call ran on, and answers the
    /// row to write. A pin replaced since, one that moved and a call that ran elsewhere fold nothing.
    pub(crate) fn fold_classifier_copy(
        &mut self,
        judged: &PinRef,
        ran_on: (&str, u64),
        model: &str,
        usage: &PinUsage,
        at: i64,
        window_ms: i64,
    ) -> Option<PinRow> {
        let pin = self.pin_mut(&judged.key()).filter(|pin| {
            pin.epoch == judged.epoch && (pin.account_id.as_str(), pin.incarnation) == ran_on
        })?;
        fold_usage(pin, usage, [0.0, 0.0, 0.0, 1.0], at, window_ms);
        pin.burn_unmetered_model = Some(model.to_string());
        Some(pin.clone())
    }

    /// Expired cooldowns, pins past their pool's idle TTL, pins whose key or pool is gone, bucket windows read
    /// longer than `BUCKET_TTL_MS` ago, and everything held against an account the registry no longer has. An id
    /// is reusable, so state the deleted account left behind would otherwise be inherited by whatever is created
    /// under that id next: a two-day cooldown would keep a brand new account out of every pool it joins. A delete
    /// and a create under one id can both land before one reload, so a row is held against the account only while
    /// the snapshot's holder carries the incarnation it names. A pin names its key's creation time too, and one
    /// whose key or account was replaced reads `deleted`: its holder is gone, whatever took the id. A `deleted` pin
    /// that `trace_stands` holds leaves as a trace in `traced` in place of `pins`. A pin taken as `expired` leaves its
    /// agent's record in `lapsed`, where a pin last used more than `LAPSED_AGENT_MS` back writes no record. A record
    /// whose pin's last use lies more than `LAPSED_AGENT_MS` back, or whose key the snapshot no longer holds under its
    /// generation, ends in `lapsed_ended`.
    pub fn purge(&mut self, snapshot: &RegistrySnapshot, now: i64) -> Purged {
        let gone =
            |account_id: &str, incarnation: u64| snapshot.holder(account_id, incarnation).is_none();
        let ttl_of =
            |key_id: &str| -> Option<i64> { snapshot.key_pool(key_id).map(affinity_ttl_ms) };
        let cooldowns: Vec<_> = self
            .cooldowns
            .iter()
            .filter(|((account_id, _), c)| c.until <= now || gone(account_id, c.incarnation))
            .map(|(k, _)| k.clone())
            .collect();
        for key in &cooldowns {
            self.cooldowns.remove(key);
        }
        let doomed: Vec<_> = self
            .pins
            .iter()
            .filter_map(|(k, p)| {
                let key_replaced = snapshot
                    .key(&p.key_id)
                    .is_some_and(|key| key.created_at != p.key_generation);
                if gone(&p.account_id, p.incarnation) || key_replaced {
                    return Some((k.clone(), "deleted"));
                }
                let ttl = ttl_of(&p.key_id);
                match ttl {
                    // No key or no pool: nothing serves the pin any more.
                    None => Some((k.clone(), "unserved")),
                    Some(ttl) if !within_ttl(ttl, p.last_used_at, now) => {
                        Some((k.clone(), "expired"))
                    }
                    Some(_) => None,
                }
            })
            .collect();
        let taken: Vec<_> = doomed
            .into_iter()
            .filter_map(|(key, reason)| self.take_pin(&key).map(|row| (row, reason)))
            .collect();
        // A move off a holder the id has moved past since closes nothing: its answer would teach the pair under that
        // holder, and `bound` reads a pair by its ids. The served side is the pin's own holder, which the take above
        // answers for.
        for memory in self.pin_memory.values_mut() {
            memory
                .observation
                .take_if(|observation| gone(&observation.left, observation.left_incarnation));
        }
        // The speed is read at the take, since the slow-down purge below drops the entry of an account that holds no
        // pin of the pool, and the last pin of an account would keep a speed of 1. A pin last used more than the
        // record's life back writes none, since its record would end at once.
        let lapsed: Vec<LapsedAgentRow> = taken
            .iter()
            .filter(|(row, reason)| {
                *reason == "expired" && within_ttl(LAPSED_AGENT_MS, row.last_used_at, now)
            })
            .filter_map(|(row, _)| {
                Some(self.lapsed_record_of(snapshot.key_pool(&row.key_id)?, row, now))
            })
            .collect();
        let ended: Vec<PinKey> = self
            .lapsed_agents
            .extract_if(|_, record| {
                !within_ttl(LAPSED_AGENT_MS, record.last_used_at, now)
                    || snapshot
                        .key_holder(&record.key_id, record.key_generation)
                        .is_none()
            })
            .map(|(key, _)| key)
            .collect();
        for record in &lapsed {
            self.keep_lapsed_agent(record.clone());
        }
        // The ended keys left the map ahead of the writes, so an ended key the map holds is one a record written this
        // pass replaced, and the key leaves the ended ones.
        let lapsed_ended = ended
            .into_iter()
            .filter(|key| !self.lapsed_agents.contains_key(key))
            .collect();
        let (traced, pins): (Vec<_>, Vec<_>) = taken
            .into_iter()
            .partition(|(row, reason)| *reason == "deleted" && trace_stands(snapshot, row, now));
        let traced = traced.into_iter().map(|(row, _)| row).collect();
        // Both purges below ask of every entry whether its account holds a pin of its pool, so the pins are read once.
        let mut pinned: HashMap<String, HashSet<String>> = HashMap::new();
        for pin in self.pins.values() {
            if let Some(key) = snapshot.key(&pin.key_id) {
                pinned
                    .entry(key.pool_id.clone())
                    .or_default()
                    .insert(pin.account_id.clone());
            }
        }
        // A move writes the key again within the selection that took the row, so a key no pin holds at the tick
        // belongs to a session that ended, to a failover or to a deleted account's trace: the task takes that row and
        // the landing comes on a later selection, so a tick between the two drops the pace and the landed pin starts a
        // new one.
        let held = &self.pins;
        self.pin_paces.retain(|key, _| held.contains_key(key));
        self.last_requests.retain(|key, _| held.contains_key(key));
        self.turn_ends.retain(|_, end| held.contains_key(&end.key));
        let slow_downs = self.purge_slow_downs(snapshot, now, &pinned);
        self.purge_projection_over(snapshot, &pinned);
        // None of these needs a deletion written: the overage rows cascade with the account and the next holder's
        // first reading replaces one left under another incarnation, the window and credits rows cascade too and
        // the purge tick drops one of another incarnation, and charges and round-robin cursors are held in memory
        // only. Samples, charges and cursors are keyed by id alone, so the reload drops those of a holder the id has
        // moved past.
        let absent = |account_id: &str| snapshot.account(account_id).is_none();
        self.overage
            .retain(|account_id, evidence| !gone(account_id, evidence.incarnation));
        self.drop_usage_based_overage(snapshot);
        self.credits
            .retain(|account_id, state| !gone(account_id, state.incarnation));
        // A pair's row cascades with either account, and its write lands only under the holders it names.
        for pairs in self.thinking_bindings.values_mut() {
            pairs.retain(|(account_a, account_b), fact| {
                !gone(account_a, fact.incarnation_a) && !gone(account_b, fact.incarnation_b)
            });
        }
        self.thinking_bindings.retain(|_, pairs| !pairs.is_empty());
        self.drop_thinking_sums_of_gone_holders(snapshot);
        // Unlike the rows above, the hours take a written cut: the task writes this age cut beside the purge, and a
        // previous holder's hours cascade with its account.
        let oldest = oldest_kept_hour(now);
        self.model_week_hours.retain(|(account_id, _), record| {
            record.hours.retain(|hour, _| *hour >= oldest);
            !record.hours.is_empty() && !gone(account_id, record.incarnation)
        });
        self.samples.retain(|account_id, _| !absent(account_id));
        self.spend_heads.retain(|account_id, _| !absent(account_id));
        self.spend_shares
            .retain(|account_id, _| !absent(account_id));
        // A bucket names a canonical model, so without the cut every model an account was ever asked for would keep
        // its buckets for the account's life.
        let expired_before = now - BUCKET_TTL_MS;
        for sample in self.samples.values_mut() {
            sample.windows.retain(|window, reading| {
                !is_bucket_window(window) || reading.observed_at >= expired_before
            });
        }
        self.charges.retain(|account_id, _| !absent(account_id));
        self.round_robin.retain(|(pool_id, _, cohort), _| {
            snapshot.pool(pool_id).is_some() && cohort.split(',').all(|id| !absent(id))
        });
        // A round's time is read within its pool's dwell alone, and a pool that left the registry has no round to
        // read. The marks live on the pins and leave with them, so the purge drops none here.
        self.shed_rounds.retain(|(pool_id, _), at| {
            snapshot
                .pool(pool_id)
                .is_some_and(|pool| round_in_dwell(pool, *at, now))
        });
        let (affinity_entries, affinity_lapses) = self
            .affinity
            .write()
            .expect("affinity lock poisoned")
            .purge(now, ttl_of, |account_id| snapshot.incarnation(account_id));
        let affinity = affinity_entries
            .iter()
            .map(|purged| (purged.model.clone(), purged.hash.clone()))
            .collect();
        self.member_spend
            .retain(|(pool_id, account_id, period), _| {
                member_spend_matches(snapshot, pool_id, account_id, *period)
            });
        Purged {
            affinity,
            affinity_entries,
            affinity_lapses,
            cooldowns,
            lapsed,
            lapsed_ended,
            pins,
            slow_downs,
            traced,
        }
    }

    /// The slow-down entries a quiet account, a switched-off pool or a passed reset leaves, removed and answered in key
    /// order: an entry whose account holds no pin of the pool, one no selection wrote for `IN_FLIGHT_RECLAIM_MS`, the
    /// backstop the reservations use, one read before its window's passed reset, which every reader already reads as
    /// cleared and whose account's pins lose their deadlines with it, and every entry of a pool whose slow-down is off
    /// or that left the registry, so a quiet account reads unslowed again without a selection. `pinned` holds the
    /// accounts a pin of each pool sits on.
    fn purge_slow_downs(
        &mut self,
        snapshot: &RegistrySnapshot,
        now: i64,
        pinned: &HashMap<String, HashSet<String>>,
    ) -> Vec<((String, String), SlowDownState)> {
        let mut gone: Vec<(String, String)> = self
            .slow_downs
            .iter()
            .filter(|((pool_id, account_id), entry)| {
                let pool = snapshot.pool(pool_id).filter(|pool| slow_down(pool));
                let pinned = pinned
                    .get(pool_id)
                    .is_some_and(|accounts| accounts.contains(account_id));
                pool.is_none()
                    || !pinned
                    || now - entry.read_at >= IN_FLIGHT_RECLAIM_MS
                    || self.slow_down_stale(account_id, entry, now)
            })
            .map(|(key, _)| key.clone())
            .collect();
        gone.sort();
        let dropped: Vec<((String, String), SlowDownState)> = gone
            .into_iter()
            .filter_map(|key| self.slow_downs.remove(&key).map(|entry| (key, entry)))
            .collect();
        for (key, entry) in &dropped {
            self.end_slow_down(key, entry, now);
            // The passed reset alone makes the pins' deadlines moot: under a switched-off pool, a pool that left the
            // registry or a quiet account, the window they were sized under still runs.
            if self.slow_down_stale(&key.1, entry, now) {
                self.drop_slow_down_deadlines(&key.1);
            }
        }
        dropped
    }

    /// Records the `Ended` edge of a removed entry's open span, keyed by pool id and account id.
    fn end_slow_down(&mut self, key: &(String, String), entry: &SlowDownState, now: i64) {
        // No start stands without its end: a dropped span ends at the factor's return, at the passed reset of the
        // window it slowed for where that reset dropped it, or at the last read where the factor never returned.
        if let Some(since) = entry.slowed_since {
            let end = span_end(entry, self.stale_reset(&key.1, entry, now));
            self.slow_down_edges
                .push((key.0.clone(), key.1.clone(), entry.ended(since, end)));
        }
    }

    /// The projection stamps no test reads: every stamp of a pool whose shedding is off or that left the registry, the
    /// 5-hour stamps of a pool that slows its pins, whose 5-hour test is the stretch, and the stamps of an account that
    /// holds no pin of the pool, so a flipped switch or a quiet account starts its wait afresh. No age drops a stamp,
    /// since a window that reads over for hours keeps the stamp of its first reading over and the round after the
    /// dwell waits no second time. The Fable reservation's stamps leave on the same terms, a pool that does not shed
    /// on the reservation counting as one whose shedding is off. `pinned` holds the accounts a pin of each pool sits
    /// on.
    fn purge_projection_over(
        &mut self,
        snapshot: &RegistrySnapshot,
        pinned: &HashMap<String, HashSet<String>>,
    ) {
        let pinned = |pool_id: &str, account_id: &str| {
            pinned
                .get(pool_id)
                .is_some_and(|accounts| accounts.contains(account_id))
        };
        self.projection_over
            .retain(|(pool_id, account_id, window), _| {
                let Some(pool) = snapshot.pool(pool_id).filter(|pool| load_shedding(pool)) else {
                    return false;
                };
                if window == FIVE_HOUR && slow_down(pool) {
                    return false;
                }
                pinned(pool_id, account_id)
            });
        self.reservation_over.retain(|(pool_id, account_id), _| {
            snapshot.pool(pool_id).is_some_and(reservation_shedding) && pinned(pool_id, account_id)
        });
    }
}

/// A moved pin's lane under the dated id: the relay composes the next request's lane from the model it admits,
/// which is the dated id from now on, so a lane still spelling the old model would read as another cache.
fn relaned(lane: &str, spelling: &str, dated_id: &str) -> String {
    lane_with_model(
        lane,
        |model| if model == spelling { dated_id } else { model },
    )
}

/// Whether the snapshot's member for `(pool_id, account_id)` still carries a budget over `period`: a member the
/// pool no longer has, or one with no budget over that period, answers false, which retires the row rather than
/// obstructing on a period nobody configured any more.
fn member_spend_matches(
    snapshot: &RegistrySnapshot,
    pool_id: &str,
    account_id: &str,
    period: BudgetPeriod,
) -> bool {
    snapshot
        .members(pool_id)
        .iter()
        .find(|m| m.account_id == account_id)
        .is_some_and(|m| m.budget(period).is_some())
}

/// The end the member's budgets hold it to at `now`: among the periods whose budget the matching row (summed over
/// that period, its bounds holding `now`) has reached, the latest `period_end`, since a day's end clears nothing
/// while the month's budget stands. `None` for a member with no budget reached.
pub fn budget_deadline(member: &PoolMember, spends: &[&MemberSpend], now: i64) -> Option<i64> {
    budget_reached(member, spends, now).map(|(_, end)| end)
}

/// The budget behind `budget_deadline`'s end: the reached period whose end is the latest, with that end.
pub(crate) fn budget_reached(
    member: &PoolMember,
    spends: &[&MemberSpend],
    now: i64,
) -> Option<(BudgetPeriod, i64)> {
    member
        .budgets()
        .filter_map(|(period, budget)| {
            spends
                .iter()
                .find(|s| s.period == period && s.period_start <= now && now < s.period_end)
                .filter(|s| s.spent_usd >= budget)
                .map(|s| (period, s.period_end))
        })
        .max_by_key(|(_, end)| *end)
}

/// The start of the current overage stretch, on first evidence and on every replacement alike: an account out of
/// overage has none, one already in it keeps the start it had, and one just entering falls back to the time the
/// evidence was observed.
fn since_of(current: Option<&OverageEvidence>, evidence: &OverageEvidence) -> Option<i64> {
    if !evidence.in_use {
        return None;
    }
    match current {
        Some(current) if current.in_use => current.since,
        _ => evidence.since.or(Some(evidence.observed_at)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(instant: &str) -> i64 {
        instant
            .parse::<jiff::Timestamp>()
            .expect("an RFC 3339 instant")
            .as_millisecond()
    }

    #[test]
    fn the_spend_reset_estimate_is_the_next_months_first_midnight_in_utc() {
        for (now, reset) in [
            ("2026-10-31T23:59:59Z", "2026-11-01T00:00:00Z"),
            ("2028-02-29T12:00:00Z", "2028-03-01T00:00:00Z"),
            ("2026-12-31T10:00:00Z", "2027-01-01T00:00:00Z"),
        ] {
            assert_eq!(spend_reset_estimate(at(now)), at(reset), "{now}");
        }
    }

    #[test]
    fn a_readings_head_reset_is_the_held_heads_where_that_head_was_observed_at_or_before_it() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        assert_eq!(
            state.head_reset_for("a", 2_000),
            None,
            "no head has named a reset"
        );
        state.record_spend_head("a", None, Some(9_000), 2_000, 1);
        assert_eq!(
            [1_999, 2_000, 9_500].map(|observed_at| state.head_reset_for("a", observed_at)),
            [None, Some(9_000), Some(9_000)],
            "a head observed after the reading names nothing of it, and one at or before it names its reset"
        );
        assert_eq!(
            spend_reading_reset(9_500, state.head_reset_for("a", 9_500)),
            spend_reset_estimate(9_500),
            "a reading past the held reset lapses at the estimate over its instant"
        );
        assert_eq!(
            state.head_reset_for("b", 9_500),
            None,
            "another account's head"
        );
    }

    #[test]
    fn a_newer_head_replaces_the_held_reset_so_a_reading_before_it_reads_none() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_spend_head("a", None, Some(9_000), 2_000, 1);
        state.record_spend_head("a", None, Some(20_000), 5_000, 1);
        assert_eq!(
            [3_000, 5_000].map(|observed_at| state.head_reset_for("a", observed_at)),
            [None, Some(20_000)],
            "the newest head alone is held, so a slower reading taken before it reads the estimate"
        );
    }

    fn burning(session: &str, burn: f64) -> (PinRow, Option<f64>) {
        let pin = PinRow {
            key_id: "k".into(),
            session_id: session.into(),
            agent_id: "main".into(),
            model: "m".into(),
            account_id: "a".into(),
            epoch: 1,
            created_at: 0,
            last_used_at: 0,
            key_generation: 0,
            incarnation: 1,
            burn: PinBurn {
                input: burn,
                ..PinBurn::default()
            },
            burn_at: None,
            burn_banded: PinBurn {
                input: burn,
                ..PinBurn::default()
            },
            burn_fast: PinBurn::default(),
            burn_unmetered: PinBurn::default(),
            burn_unmetered_model: None,
            last_input_tokens: 0,
            last_refresh_at: 0,
            cache_ttl_ms: 300_000,
            shed: None,
            static_hash: None,
            tail_hash: None,
            lane: crate::lane_key("m", "standard", "none", "-"),
            entrypoint: None,
            mark: None,
            auxiliary_only: false,
            effort: None,
            ended: false,
            thinking_sums: Default::default(),
            bind: None,
            compacted: false,
            parent_agent_id: None,
            marker: None,
            keepalive_stopped: false,
        };
        (pin, Some(burn))
    }

    /// A report of one message boundary under `model`, as a completed answer on account "a" files it.
    fn boundary_report(model: &str) -> crate::affinity::AffinityReport {
        crate::affinity::AffinityReport {
            account_id: "a".into(),
            incarnation: 1,
            key_id: "k".into(),
            key_generation: 1,
            canonical_model: model.into(),
            lane: crate::lane_key(model, "standard", "none", "-"),
            root: "s".into(),
            static_boundaries: std::sync::Arc::from([]),
            message_boundaries: std::sync::Arc::from(["b1".to_string()]),
            static_sizes: Vec::new(),
            static_hold_ttls: Vec::new(),
            static_ttl_ms: None,
            message_ttl_ms: None,
            cache_touched: false,
            prefix_tokens: 0,
            now: 1_000,
            cache_write_5m_tokens: None,
            cache_write_1h_tokens: None,
            uniform_ttl_ms: None,
            request_id: "r-1".into(),
            seq: 1,
            attempt: 1,
            message_id: None,
        }
    }

    /// Whether a report filed under `spelling` lands at `dated`, the dated id the map was told it resolves to.
    /// `dated` is no spelling of its own, so the lookup below reads that exact key.
    fn lands_at_the_dated_id(state: &RoutingState, spelling: &str) -> bool {
        let map = state.affinity();
        let mut map = map.write().unwrap();
        map.record(&boundary_report(spelling));
        map.entry("dated", "b1").is_some()
    }

    #[test]
    fn forgetting_an_accounts_sample_forgets_its_credits_state_too() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_credits(
            "a",
            CreditsState {
                enabled: false,
                disabled_reason: Some("out_of_credits".into()),
                utilization: None,
                observed_at: 1_000,
                incarnation: 1,
            },
        );
        state.forget_sample("a");
        assert_eq!(state.credits("a"), None);
    }

    /// A registry that reads `a` ready under incarnation 1 at `revision`, off the mark. A reconcile against it keeps a
    /// funding entry whose mark the writer has not acknowledged or acknowledged at a revision above `revision`, and
    /// drops one acknowledged at `revision` or below.
    fn ready_at(revision: u64) -> RegistrySnapshot {
        RegistrySnapshot::from_load(
            phoebis_store::RegistryLoad {
                accounts: vec![phoebis_store::AccountRow {
                    revision,
                    ..phoebis_store::AccountRow::for_tests("a", AccountKind::Oauth)
                }],
                ..phoebis_store::RegistryLoad::default()
            },
            [0; 32],
            0,
            1,
        )
    }

    #[test]
    fn two_funding_marks_in_one_millisecond_take_two_ordinals_and_only_the_second_ones_acknowledgment_credits_it(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let first = state.funding_marked("a", 1, 1_000, 300_000);
        let second = state.funding_marked("a", 1, 1_000, 300_000);
        assert_eq!(
            (first, second),
            (1, 2),
            "an account's ordinals start at 1 and each mark takes the next one"
        );
        assert_eq!(
            (
                state.funding_retries(),
                state.funding_marked_since("a", first),
                state.funding_marked_since("a", second)
            ),
            (vec![("a".to_string(), 301_000)], true, false),
            "the second mark's entry stands under its own ordinal"
        );
        state.funding_written("a", 1, first, None);
        state.reconcile_funding_retries(&ready_at(4));
        assert_eq!(
            state.funding_retries(),
            vec![("a".to_string(), 301_000)],
            "the first write's acknowledgment names the entry the second mark replaced"
        );
        state.funding_written("a", 1, second, Some(5));
        state.reconcile_funding_retries(&ready_at(4));
        assert_eq!(state.funding_retries().len(), 1);
        state.reconcile_funding_retries(&ready_at(5));
        assert!(
            state.funding_retries().is_empty(),
            "the second write's acknowledgment credits its entry at revision 5"
        );
    }

    #[test]
    fn a_funding_mark_after_a_clock_stepped_back_takes_the_next_ordinal_and_retries_from_that_clock(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let first = state.funding_marked("a", 1, 10_000, 300_000);
        let second = state.funding_marked("a", 1, 5_000, 300_000);
        assert_eq!(
            (
                state.funding_retries(),
                state.funding_marked_since("a", first),
                state.funding_marked_since("a", first + 1)
            ),
            (vec![("a".to_string(), 305_000)], true, false),
            "the second entry takes the first's ordinal plus one and retries from the stepped-back clock"
        );
        state.funding_written("a", 1, first, Some(4));
        state.reconcile_funding_retries(&ready_at(4));
        assert_eq!(
            state.funding_retries(),
            vec![("a".to_string(), 305_000)],
            "the first write's acknowledgment names its own ordinal"
        );
        state.funding_written("a", 1, second, Some(5));
        state.reconcile_funding_retries(&ready_at(4));
        assert_eq!(state.funding_retries().len(), 1);
        state.reconcile_funding_retries(&ready_at(5));
        assert!(
            state.funding_retries().is_empty(),
            "the second write's acknowledgment credits its entry at revision 5"
        );
    }

    #[test]
    fn an_accounts_funding_ordinals_outlive_a_cleared_retry_so_a_claim_after_the_clear_takes_the_next_one(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let marked = state.funding_marked("a", 1, 1_000, 300_000);
        state.funding_cleared("a");
        let claimed = state.claim_funding_retry("a", 1, 7, 2_000);
        assert_eq!(
            claimed,
            marked + 1,
            "the entry the claim makes takes the account's next ordinal"
        );
        assert!(
            state.funding_marked_since("a", marked),
            "a success dispatched under the cleared mark reads a newer entry standing"
        );
        assert!(!state.funding_marked_since("a", claimed));
        assert_eq!(
            state.claim_funding_retry("a", 1, 8, 3_000),
            claimed,
            "a claim on a standing entry answers that entry's ordinal"
        );
    }

    #[test]
    fn a_loaded_resolution_files_a_report_under_the_spelling_at_its_dated_id() {
        let state = RoutingState::from_load(RoutingLoad {
            resolutions: vec![ResolutionRow {
                spelling: "spelling".into(),
                dated_id: "dated".into(),
                resolved_at: 0,
            }],
            ..RoutingLoad::default()
        });
        assert!(lands_at_the_dated_id(&state, "spelling"));
    }

    #[test]
    fn a_resolution_applied_after_the_load_files_a_later_report_under_the_spelling_at_its_dated_id()
    {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.rekey("spelling", "dated", 0);
        assert!(lands_at_the_dated_id(&state, "spelling"));
    }

    #[test]
    fn a_pins_fast_usage_moves_with_a_rekey_and_leaves_with_the_pin() {
        let (pin, _) = burning("s", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        let fast = PinBurn {
            input: 2.0,
            ..PinBurn::default()
        };
        // A fast answer's renewal folds its usage into the fast copy alone. Two input tokens over a one-second window
        // on a pin with no earlier fold read 2 tokens a second.
        fold_usage(
            state.pin_mut(&pin.key()).expect("the loaded pin"),
            &PinUsage {
                input: 2,
                ..PinUsage::default()
            },
            [0.0, 0.0, 1.0, 0.0],
            0,
            1_000,
        );
        state.rekey("m", "m-20260101", 0);
        let dated = PinKey {
            model: "m-20260101".into(),
            ..pin.key()
        };
        assert_eq!(
            state
                .pins()
                .into_iter()
                .map(|p| (p.key(), p.burn_fast))
                .collect::<Vec<_>>(),
            vec![(dated.clone(), fast)],
            "the rekey carries the fast usage to the dated id"
        );
        state.remove_pin(&dated);
        assert!(
            !state
                .pins()
                .iter()
                .any(|p| p.burn_fast != PinBurn::default()),
            "the fast usage leaves with the pin"
        );
    }

    #[test]
    fn a_pins_unmetered_usage_moves_with_a_rekey_leaves_with_the_pin_and_never_reaches_a_fresh_pin_under_its_key(
    ) {
        let (pin, _) = burning("s", 1.0);
        let unmetered = PinBurn {
            input: 2.0,
            ..PinBurn::default()
        };
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![PinRow {
                burn_unmetered: unmetered,
                ..pin.clone()
            }],
            ..RoutingLoad::default()
        });
        state.rekey("m", "m-20260101", 0);
        let dated = PinKey {
            model: "m-20260101".into(),
            ..pin.key()
        };
        assert_eq!(
            state
                .pins()
                .into_iter()
                .map(|p| (p.key(), p.burn_unmetered))
                .collect::<Vec<_>>(),
            vec![(dated.clone(), unmetered)],
            "the rekey carries the unmetered usage to the dated id"
        );
        state.put_pin(PinRow {
            epoch: 2,
            ..pin.clone()
        });
        assert_eq!(
            state.pin(&dated).map(|p| p.burn_unmetered),
            Some(PinBurn::default()),
            "a fresh pin under the key starts without the replaced pin's unmetered usage"
        );
        state.put_pin(PinRow {
            epoch: 3,
            burn_unmetered: unmetered,
            ..pin
        });
        state.remove_pin(&dated);
        assert!(
            !state
                .pins()
                .iter()
                .any(|p| p.burn_unmetered != PinBurn::default()),
            "the unmetered usage leaves with the pin"
        );
    }

    #[test]
    fn a_rekey_carries_an_ended_agents_mark_to_the_dated_id() {
        let (pin, _) = burning("s", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.mark_ended(&pin.key());
        state.rekey("m", "m-20260101", 0);
        let dated = PinKey {
            model: "m-20260101".into(),
            ..pin.key()
        };
        assert!(
            state.pin(&dated).is_some_and(|p| p.ended),
            "the finished agent's pin stays out of the demand under the dated id"
        );
    }

    #[test]
    fn a_live_row_the_rekey_moves_over_an_ended_dated_row_reads_live() {
        let (spelled, _) = burning("s", 1.0);
        let spelled = PinRow {
            last_used_at: 2,
            ..spelled
        };
        let dated = PinRow {
            model: "m-20260101".into(),
            last_used_at: 1,
            ..spelled.clone()
        };
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![spelled, dated.clone()],
            ..RoutingLoad::default()
        });
        state.mark_ended(&dated.key());
        state.rekey("m", "m-20260101", 0);
        assert_eq!(
            (
                state.pin(&dated.key()).map(|p| p.last_used_at),
                state.pin(&dated.key()).is_some_and(|p| p.ended)
            ),
            (Some(2), false),
            "the newer spelled row replaces the dated one, and its live agent keeps its demand"
        );
    }

    #[test]
    fn a_flagged_pin_reads_warm_by_its_last_use_and_an_unflagged_one_by_its_last_refresh() {
        // Refreshed at its placement at 0, used last at 200 000, under a five-minute TTL.
        let flagged = PinRow {
            last_used_at: 200_000,
            auxiliary_only: true,
            ..burning("s", 1.0).0
        };
        let unflagged = PinRow {
            auxiliary_only: false,
            ..flagged.clone()
        };
        assert!(
            warm(&flagged, 499_999),
            "flagged, a millisecond short of one TTL after the last use"
        );
        assert!(
            !warm(&flagged, 500_000),
            "flagged, one TTL after the last use"
        );
        assert!(
            warm(&unflagged, 299_999),
            "unflagged, a millisecond short of one TTL after the last refresh"
        );
        assert!(
            !warm(&unflagged, 300_000),
            "unflagged, one TTL after the last refresh, whatever used it since"
        );
    }

    #[test]
    fn a_load_reads_each_pins_flag_from_its_row_whatever_its_stamps() {
        let flagged = PinRow {
            created_at: 1_000,
            last_refresh_at: 1_000,
            auxiliary_only: true,
            ..burning("flagged", 1.0).0
        };
        let conversation = PinRow {
            created_at: 1_000,
            last_refresh_at: 1_000,
            ..burning("conversation", 1.0).0
        };
        let state = RoutingState::from_load(RoutingLoad {
            pins: vec![flagged.clone(), conversation.clone()],
            ..RoutingLoad::default()
        });
        assert!(
            state.pin(&flagged.key()).is_some_and(|p| p.auxiliary_only),
            "a row stored with the flag reads flagged"
        );
        assert!(
            !state
                .pin(&conversation.key())
                .is_some_and(|p| p.auxiliary_only),
            "a row whose last refresh is its creation and that carries no flag reads as a conversation pin"
        );
    }

    #[test]
    fn a_pins_flag_is_its_rows_and_leaves_with_it() {
        let pin = PinRow {
            last_refresh_at: 1_000,
            auxiliary_only: true,
            ..burning("s", 1.0).0
        };
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.put_pin(PinRow {
            last_used_at: 5_000,
            ..pin.clone()
        });
        assert!(
            state.pin(&pin.key()).is_some_and(|p| p.auxiliary_only),
            "a renewal under the same epoch writes the flag the caller read"
        );
        state.put_pin(PinRow {
            epoch: 2,
            auxiliary_only: false,
            ..pin.clone()
        });
        assert!(
            !state.pin(&pin.key()).is_some_and(|p| p.auxiliary_only),
            "a fresh row under the key reads its own flag, not the replaced pin's"
        );
        state.put_pin(PinRow {
            epoch: 3,
            ..pin.clone()
        });
        state.remove_pin(&pin.key());
        assert!(
            !state.pin(&pin.key()).is_some_and(|p| p.auxiliary_only),
            "the flag leaves with the row"
        );
    }

    #[test]
    fn a_flagged_pin_rekeyed_to_its_dated_id_stays_flagged() {
        let pin = PinRow {
            last_refresh_at: 1_000,
            auxiliary_only: true,
            ..burning("s", 1.0).0
        };
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.rekey("m", "m-20260101", 0);
        let dated = PinKey {
            model: "m-20260101".into(),
            ..pin.key()
        };
        assert_eq!(
            state
                .pins()
                .iter()
                .map(|p| (p.key(), p.auxiliary_only))
                .collect::<Vec<_>>(),
            vec![(dated.clone(), true)],
            "the rekey moves the row with its flag to the dated id and leaves none under the spelling"
        );
        assert!(state.pin(&dated).is_some_and(|p| p.auxiliary_only));
    }

    #[test]
    fn a_fact_learned_under_the_spelling_reads_bound_under_the_dated_id_after_the_resolution() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.learn_binding(
            "m",
            ("a", 1),
            ("b", 2),
            Binding::Bound(Some(BindingReason::EndUser)),
            10,
        );
        let (write, _) = state.rekey("m", "m-20260101", 20);
        assert!(
            state.bound(&no_pools(), "m-20260101", "a", "b"),
            "the pair reads bound under the dated id"
        );
        assert_eq!(
            (write.delete_bindings, write.upsert_bindings),
            (
                vec![("m".to_string(), "a".to_string(), "b".to_string())],
                vec![ThinkingBindingRow {
                    model: "m-20260101".into(),
                    account_a: "a".into(),
                    incarnation_a: 1,
                    account_b: "b".into(),
                    incarnation_b: 2,
                    bound: true,
                    observed_at: 10,
                    reason: Some(BindingReason::EndUser),
                }]
            ),
            "the write deletes the spelling's row and writes the fact under the dated id as it was observed"
        );
    }

    /// Whether the pair of `a` and `b` reads bound under `m-20260101` once `m` resolves to it, with the facts the
    /// rekey writes: the dated id holds a kept fact observed at `dated_at`, loaded as a start loads it, and the
    /// spelling a bound one learned at `spelled_at`.
    fn merged(dated_at: i64, spelled_at: i64) -> (bool, Vec<ThinkingBindingRow>) {
        let mut state = RoutingState::from_load(RoutingLoad {
            thinking_bindings: vec![ThinkingBindingRow {
                model: "m-20260101".into(),
                account_a: "a".into(),
                incarnation_a: 1,
                account_b: "b".into(),
                incarnation_b: 1,
                bound: false,
                observed_at: dated_at,
                reason: None,
            }],
            ..RoutingLoad::default()
        });
        state.learn_binding("m", ("a", 1), ("b", 1), Binding::Bound(None), spelled_at);
        let (write, _) = state.rekey("m", "m-20260101", 30);
        (
            state.bound(&no_pools(), "m-20260101", "a", "b"),
            write.upsert_bindings,
        )
    }

    #[test]
    fn the_newer_fact_stands_where_both_ids_hold_one_for_a_pair() {
        assert_eq!(
            merged(20, 10),
            (false, Vec::new()),
            "the dated id's newer kept fact stands"
        );
        assert_eq!(
            merged(10, 20),
            (
                true,
                vec![ThinkingBindingRow {
                    model: "m-20260101".into(),
                    account_a: "a".into(),
                    incarnation_a: 1,
                    account_b: "b".into(),
                    incarnation_b: 1,
                    bound: true,
                    observed_at: 20,
                    reason: None,
                }]
            ),
            "the spelling's newer bound fact stands and is written under the dated id"
        );
        assert_eq!(
            merged(10, 10),
            (false, Vec::new()),
            "on a tie the dated id's own fact stands"
        );
    }

    #[test]
    fn a_second_resolution_leaves_the_first_dated_ids_facts_and_writes_none() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.learn_binding("m", ("a", 1), ("b", 1), Binding::Bound(None), 10);
        state.rekey("m", "m-20260101", 20);
        let (second, _) = state.rekey("m", "m-20260201", 30);
        assert_eq!(
            (
                state.bound(&no_pools(), "m-20260101", "a", "b"),
                state.bound(&no_pools(), "m-20260201", "a", "b")
            ),
            (true, false),
            "the fact stays under the first dated id, and the second holds none"
        );
        assert_eq!(
            (second.delete_bindings, second.upsert_bindings),
            (Vec::new(), Vec::new()),
            "the second resolution writes no fact"
        );
    }

    #[test]
    fn a_listed_row_matches_an_id_that_ends_with_its_text_or_continues_it_with_a_hyphen() {
        assert_eq!(
            [
                "claude-fable-5-2",
                "claude-fable-5-2-20261101",
                "claude-fable-5-20",
                "claude-fable-5-3",
                "claude-fable-5",
            ]
            .map(binds_thinking),
            [true, true, false, false, false],
            "the row fable-5-2 matches its id and a dated id of it, and no longer version, other version or earlier model"
        );
    }

    /// The record a lapsed agent of session `s` leaves under `model` on `account`, its pin last used at
    /// `last_used_at`.
    fn lapsed(model: &str, account: &str, last_used_at: i64) -> LapsedAgentRow {
        lapsed_of(
            &PinRow {
                model: model.into(),
                account_id: account.into(),
                last_used_at,
                ..burning("s", 1.0).0
            },
            1.0,
            last_used_at,
        )
    }

    /// The record `lapsed_agent` reads under session `s`'s dated key once `m` resolves to `m-20260101` over a state
    /// loaded with `records`, with the records the rekey deletes and writes.
    fn rekeyed_record(
        records: Vec<LapsedAgentRow>,
    ) -> (Option<LapsedAgentRow>, Vec<PinKey>, Vec<LapsedAgentRow>) {
        let mut state = RoutingState::from_load(RoutingLoad {
            lapsed_agents: records,
            ..RoutingLoad::default()
        });
        let (write, _) = state.rekey("m", "m-20260101", 30);
        (
            state
                .lapsed_agent(&lapsed("m-20260101", "a", 0).key())
                .cloned(),
            write.delete_lapsed_agents,
            write.upsert_lapsed_agents,
        )
    }

    #[test]
    fn a_lapsed_agents_record_follows_a_resolution_and_the_later_last_use_stands() {
        let dated_form = |record: &LapsedAgentRow| LapsedAgentRow {
            model: "m-20260101".into(),
            ..record.clone()
        };
        let spelled = lapsed("m", "a", 10);
        assert_eq!(
            rekeyed_record(vec![spelled.clone()]),
            (
                Some(dated_form(&spelled)),
                vec![spelled.key()],
                vec![dated_form(&spelled)]
            ),
            "the record moves to the dated key with the dated id as its model"
        );
        let dated = lapsed("m-20260101", "b", 10);
        assert_eq!(
            rekeyed_record(vec![spelled.clone(), dated.clone()]),
            (Some(dated.clone()), vec![spelled.key()], Vec::new()),
            "on the same last use the dated record stands"
        );
        let later = lapsed("m", "a", 11);
        assert_eq!(
            rekeyed_record(vec![later.clone(), dated]),
            (
                Some(dated_form(&later)),
                vec![later.key()],
                vec![dated_form(&later)]
            ),
            "a spelled record one millisecond later replaces the dated one"
        );
    }

    #[test]
    fn a_rekey_leaves_no_lapsed_agents_record_beside_a_pin_under_the_dated_key() {
        let pin = |session: &str, model: &str| PinRow {
            model: model.into(),
            ..burning(session, 1.0).0
        };
        let record = |session: &str, model: &str| lapsed_of(&pin(session, model), 1.0, 0);
        // s1's record stands under the spelling and its pin under the dated id, s2's the other way round.
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin("s1", "m-20260101"), pin("s2", "m")],
            lapsed_agents: vec![record("s1", "m"), record("s2", "m-20260101")],
            ..RoutingLoad::default()
        });
        let (write, _) = state.rekey("m", "m-20260101", 30);
        let dated = |session: &str| pin(session, "m-20260101").key();
        assert_eq!(
            state.lapsed_agent(&dated("s2")),
            None,
            "a dated record under a key onto which a pin moved leaves"
        );
        assert_eq!(
            state.lapsed_agent(&dated("s1")),
            None,
            "a spelled record whose dated key holds a pin lands nowhere"
        );
        assert_eq!(
            (
                write
                    .delete_lapsed_agents
                    .into_iter()
                    .collect::<HashSet<_>>(),
                write.upsert_lapsed_agents
            ),
            (
                HashSet::from([pin("s1", "m").key(), dated("s2")]),
                Vec::new()
            ),
            "the write deletes both records and writes none"
        );
    }

    /// A state that holds session `s1`'s pin under `claude-sonnet-4-5` on `a` and a model rejection of `b` under the
    /// same spelling.
    fn spelled_pin_and_cooldown() -> RoutingState {
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![PinRow {
                model: "claude-sonnet-4-5".into(),
                lane: crate::lane_key("claude-sonnet-4-5", "standard", "none", "-"),
                ..burning("s1", 1.0).0
            }],
            ..RoutingLoad::default()
        });
        state.record_cooldown(CooldownRow {
            account_id: "b".into(),
            scope: CooldownScope::Model("claude-sonnet-4-5".into()),
            until: 1_000 + HOUR_MS,
            set_at: 0,
            reason: crate::select::MODEL_REJECTED_REASON.into(),
            window: "model_rejection".into(),
            source_request_id: None,
            incarnation: 1,
            spend_share: None,
        });
        state
    }

    #[test]
    fn a_resolution_moves_every_row_in_one_rekey_and_a_repeat_carries_only_the_resolution() {
        let mut state = spelled_pin_and_cooldown();
        let (first, _) = state.rekey("claude-sonnet-4-5", "claude-sonnet-4-5-20250929", 2_000);
        assert_eq!(
            (
                first.delete_pins.len(),
                first
                    .upsert_pins
                    .iter()
                    .map(|p| p.model.as_str())
                    .collect::<Vec<_>>()
            ),
            (1, vec!["claude-sonnet-4-5-20250929"]),
            "the pin moves: {first:?}"
        );
        assert_eq!(
            (
                first.delete_cooldowns.clone(),
                first
                    .upsert_cooldowns
                    .iter()
                    .map(|c| (c.account_id.as_str(), &c.scope))
                    .collect::<Vec<_>>()
            ),
            (
                vec![(
                    "b".to_string(),
                    CooldownScope::Model("claude-sonnet-4-5".into())
                )],
                vec![(
                    "b",
                    &CooldownScope::Model("claude-sonnet-4-5-20250929".into())
                )]
            ),
            "and the cooldown with it: {first:?}"
        );
        assert_eq!(first.resolution.resolved_at, 2_000);
        let (second, _) = state.rekey("claude-sonnet-4-5", "claude-sonnet-4-5-20250929", 3_000);
        assert!(
            second.delete_pins.is_empty()
                && second.upsert_pins.is_empty()
                && second.delete_cooldowns.is_empty()
                && second.upsert_cooldowns.is_empty(),
            "a repeat moves nothing that already moved: {second:?}"
        );
        assert_eq!(
            (
                second.resolution.dated_id.as_str(),
                second.resolution.resolved_at
            ),
            ("claude-sonnet-4-5-20250929", 3_000),
            "and carries the resolution row alone"
        );
    }

    #[test]
    fn a_resolution_never_moves_a_spelling_to_a_dated_id_that_is_not_newer() {
        let mut state = spelled_pin_and_cooldown();
        state.rekey("claude-sonnet-4-5", "claude-sonnet-4-5-20250929", 2_000);
        let (regressed, _) = state.rekey("claude-sonnet-4-5", "claude-sonnet-4-5-20250601", 3_000);
        assert!(
            regressed.delete_pins.is_empty()
                && regressed.upsert_pins.is_empty()
                && regressed.delete_cooldowns.is_empty()
                && regressed.upsert_cooldowns.is_empty(),
            "an older snapshot moves nothing: {regressed:?}"
        );
        assert_eq!(
            (
                regressed.resolution.dated_id.as_str(),
                regressed.resolution.resolved_at
            ),
            ("claude-sonnet-4-5-20250929", 3_000),
            "the mapping stays at the newer snapshot"
        );
        assert_eq!(
            state.canonical("claude-sonnet-4-5"),
            "claude-sonnet-4-5-20250929",
            "a lookup still answers the newer snapshot"
        );
    }

    #[test]
    fn a_rekeyed_pin_keeps_its_pace_under_the_new_key() {
        const AVERAGE_MS: i64 = 1_800_000;
        let (pin, _) = burning("s1", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.fold_pace(&pin.key(), 0, AVERAGE_MS);
        state.fold_pace(&pin.key(), 10_000, AVERAGE_MS);
        assert_eq!(
            state.pin_pace(&pin.key()).and_then(|p| p.cycle_ms),
            Some(10_000.0)
        );
        state.rekey("m", "m-20260101", 20_000);
        let dated = PinKey {
            model: "m-20260101".into(),
            ..pin.key()
        };
        assert!(state.pin(&dated).is_some(), "the rekey moved the pin");
        assert_eq!(
            state.pin_pace(&dated).and_then(|p| p.cycle_ms),
            Some(10_000.0),
            "the pace moved with it"
        );
        assert!(state.pin_pace(&pin.key()).is_none());
    }

    #[test]
    fn a_turn_end_under_the_spelling_and_one_under_another_model_both_answer_their_turns_account_and_incarnation_behind_the_resolution(
    ) {
        let (spelled, _) = burning("s", 1.0);
        let other = PinRow {
            model: "n".into(),
            account_id: "b".into(),
            incarnation: 2,
            ..burning("t", 1.0).0
        };
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![spelled.clone(), other.clone()],
            ..RoutingLoad::default()
        });
        state.note_turn_end(&spelled.key(), "a", 1);
        state.note_turn_end(&other.key(), "b", 2);
        let ends = |state: &RoutingState| {
            ["s", "t"].map(|session| {
                state
                    .latest_turn_end("k", session)
                    .map(|end| (end.account_id.clone(), end.incarnation))
            })
        };
        let recorded = [Some(("a".to_string(), 1)), Some(("b".to_string(), 2))];
        assert_eq!(ends(&state), recorded);
        state.rekey("m", "m-20260101", 0);
        assert_eq!(
            ends(&state),
            recorded,
            "the turn under the spelling follows its pin to the dated id, and the turn under another model stays"
        );
    }

    /// A pin of session `s`'s main agent under `model` on `account`, placed at `created_at` and used last at
    /// `last_used_at`.
    fn landing(model: &str, account: &str, created_at: i64, last_used_at: i64) -> PinRow {
        PinRow {
            model: model.into(),
            account_id: account.into(),
            created_at,
            last_used_at,
            ..burning("s", 1.0).0
        }
    }

    /// The model and account of the row `session_latest_pin` answers for session `s`'s main agent under `model`.
    fn latest<'a>(state: &'a RoutingState, model: &str) -> Option<(&'a str, &'a str)> {
        state
            .session_latest_pin("k", "s", "main", model)
            .map(|p| (p.model.as_str(), p.account_id.as_str()))
    }

    #[test]
    fn the_sessions_latest_pin_is_its_newest_row_across_the_model_keys_and_none_for_a_session_with_no_row(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        for pin in [
            landing("m", "a", 0, 1_000),
            landing("n", "b", 0, 2_000),
            PinRow {
                agent_id: "sub".into(),
                ..landing("o", "c", 0, 3_000)
            },
            PinRow {
                session_id: "t".into(),
                ..landing("o", "c", 0, 3_000)
            },
            PinRow {
                key_id: "j".into(),
                ..landing("o", "c", 0, 3_000)
            },
        ] {
            state.put_pin(pin);
        }
        assert_eq!(
            latest(&state, "m"),
            Some(("n", "b")),
            "the row the session's other model used last, the rows of another agent, session or key aside"
        );
        assert_eq!(state.session_latest_pin("k", "none", "main", "m"), None);
    }

    #[test]
    fn the_sessions_latest_pin_leaves_out_a_pin_only_auxiliary_requests_use() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let auxiliary = PinRow {
            auxiliary_only: true,
            ..landing("n", "b", 1_500, 2_000)
        };
        state.put_pin(landing("m", "a", 0, 1_000));
        state.put_pin(auxiliary.clone());
        assert_eq!(
            latest(&state, "m"),
            Some(("m", "a")),
            "the auxiliary call's landing is no landing of the session"
        );
        state.put_pin(PinRow {
            auxiliary_only: false,
            ..auxiliary
        });
        assert_eq!(
            latest(&state, "m"),
            Some(("n", "b")),
            "a refreshing turn on the pin makes it one"
        );
    }

    #[test]
    fn rows_used_at_one_instant_answer_the_later_placement_then_the_requests_own_model() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.put_pin(landing("m", "a", 500, 1_000));
        state.put_pin(landing("n", "b", 600, 1_000));
        assert_eq!(latest(&state, "m"), Some(("n", "b")), "the later placement");
        state.put_pin(landing("o", "c", 600, 1_000));
        assert_eq!(
            latest(&state, "n"),
            Some(("n", "b")),
            "placed at one instant too, the row under the request's own model"
        );
        assert_eq!(latest(&state, "o"), Some(("o", "c")));
        assert_eq!(
            latest(&state, "m"),
            Some(("o", "c")),
            "neither row the request's own, the greater model id"
        );
    }

    #[test]
    fn a_rate_left_none_prices_a_burn_only_when_the_pin_burns_none_of_that_type() {
        let table = RateTable {
            rows: HashMap::from([(
                "claude-guess".to_string(),
                Rates {
                    input: Some(2.0),
                    cache_read: None,
                    write_5m: Some(0.0),
                    write_1h: Some(0.0),
                    output: Some(1.0),
                },
            )]),
            long_context: HashMap::new(),
            fallback: RateTable::unit().fallback,
        };
        let input_only = PinBurn {
            input: 3.0,
            ..PinBurn::default()
        };
        assert_eq!(table.price_burn("claude-guess", &input_only, 0), Some(6.0));
        let with_reads = PinBurn {
            input: 3.0,
            cache_read: 1.0,
            ..PinBurn::default()
        };
        assert_eq!(
            table.price_burn("claude-guess", &with_reads, 0),
            None,
            "a burned type without a rate"
        );
        assert_eq!(
            table.price(
                "claude-guess",
                PinUsage {
                    input: 1,
                    ..PinUsage::default()
                },
                0
            ),
            Some(2.0)
        );
        assert_eq!(
            table.price(
                "claude-guess",
                PinUsage {
                    cache_read: 1,
                    ..PinUsage::default()
                },
                0
            ),
            None
        );
        assert_eq!(
            table.price(
                "gpt-5",
                PinUsage {
                    cache_read: 1,
                    ..PinUsage::default()
                },
                0
            ),
            Some(1.0),
            "the fallback"
        );
    }

    #[test]
    fn a_dated_model_id_prices_at_its_undated_row_and_an_unlisted_one_at_the_fallback() {
        let table = RateTable {
            rows: [
                (
                    "claude-sonnet-4-5".to_string(),
                    Rates {
                        input: Some(3.0),
                        cache_read: Some(0.25),
                        write_5m: Some(3.75),
                        write_1h: Some(6.0),
                        output: Some(15.0),
                    },
                ),
                (
                    "claude-fable-5-1".to_string(),
                    Rates {
                        input: Some(5.0),
                        cache_read: Some(0.5),
                        write_5m: Some(6.25),
                        write_1h: Some(10.0),
                        output: Some(25.0),
                    },
                ),
            ]
            .into_iter()
            .collect(),
            long_context: HashMap::new(),
            fallback: Rates::flat(1.0),
        };
        let usage = PinUsage {
            input: 10,
            cache_read: 100,
            write_5m: 4,
            write_1h: 2,
            output: 3,
        };
        let prompt = usage.input + usage.cache_read + usage.write_5m + usage.write_1h;
        assert_eq!(
            table.price("claude-sonnet-4-5-20250929", usage, prompt),
            Some(30.0 + 25.0 + 15.0 + 12.0 + 45.0),
            "the dated id prices at the undated sonnet row"
        );
        assert_eq!(
            table.price("claude-fable-5-1-20260601", usage, prompt),
            Some(50.0 + 50.0 + 25.0 + 20.0 + 75.0),
            "and the dated fable id at its own row, not the fallback"
        );
        assert_eq!(
            table.price("claude-opus-5-20260101", usage, prompt),
            Some(10.0 + 100.0 + 4.0 + 2.0 + 3.0),
            "a model no row names prices at the fallback"
        );
    }

    #[test]
    fn a_long_context_row_prices_a_prompt_over_its_threshold_at_its_own_rates() {
        // An undated row with a long-context set beside an exact dated row without one: the dated snapshot is
        // priced its own way.
        let table = RateTable {
            rows: HashMap::from([
                ("claude-haiku-5-5".to_string(), Rates::flat(1.0)),
                ("claude-haiku-5-5-20260101".to_string(), Rates::flat(2.0)),
            ]),
            long_context: HashMap::from([(
                "claude-haiku-5-5".to_string(),
                LongContextRates {
                    over: 1_000,
                    rates: Rates::flat(5.0),
                },
            )]),
            fallback: Rates::flat(10.0),
        };
        let one = PinUsage {
            input: 1,
            ..PinUsage::default()
        };
        assert_eq!(
            table.price("claude-haiku-5-5", one, 1_000),
            Some(1.0),
            "a prompt of exactly `over` reads the row"
        );
        assert_eq!(
            table.price("claude-haiku-5-5", one, 1_001),
            Some(5.0),
            "one token more reads the long-context rates"
        );
        assert_eq!(
            table.price("claude-haiku-5-5-20260301", one, 1_001),
            Some(5.0),
            "a dated id with no row of its own reads its undated long-context row"
        );
        assert_eq!(
            table.price("claude-haiku-5-5-20260101", one, 1_000),
            Some(2.0),
            "an exact dated row wins at the threshold"
        );
        assert_eq!(
            table.price("claude-haiku-5-5-20260101", one, 1_001),
            Some(2.0),
            "and over it, the key resolved as `PriceTable::entry` resolves it, never the undated row's long-context rates"
        );
        assert_eq!(
            table.price("gpt-5", one, 1_001),
            Some(10.0),
            "an unlisted model reads the fallback whatever its prompt"
        );
        let burn = PinBurn {
            input: 2.0,
            ..PinBurn::default()
        };
        assert_eq!(
            table.price_burn("claude-haiku-5-5", &burn, 1_001),
            Some(10.0)
        );
        assert!(RateTable::unit().long_context.is_empty());
    }

    #[test]
    fn a_head_sample_for_one_model_keeps_the_buckets_of_another_and_an_older_reading_never_replaces_a_newer_one(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let reading = |utilization: f64, observed_at: i64| WindowReading {
            utilization,
            reset: None,
            observed_at,
            source: WindowSource::Head,
            plan: None,
            tier: None,
        };
        state.record_sample(
            "a",
            UtilizationSample {
                observed_at: 2_000,
                ..Default::default()
            }
            .with("itpm:x", reading(0.4, 2_000)),
            2_000,
        );
        state.record_sample(
            "a",
            UtilizationSample {
                observed_at: 2_100,
                ..Default::default()
            }
            .with("itpm:y", reading(0.6, 2_100)),
            2_100,
        );
        let stored = state.sample("a").expect("a sample was recorded");
        assert_eq!(
            stored.reading("itpm:x").map(|r| r.utilization),
            Some(0.4),
            "the head sample for y kept x's bucket"
        );
        assert_eq!(stored.reading("itpm:y").map(|r| r.utilization), Some(0.6));

        let moved = state.record_sample(
            "a",
            UtilizationSample {
                observed_at: 1_000,
                ..Default::default()
            }
            .with("itpm:x", reading(0.9, 1_000)),
            2_100,
        );
        assert!(
            moved.moved.is_empty(),
            "1_000 is older than the 2_000 x already carries"
        );
        assert_eq!(
            state
                .sample("a")
                .unwrap()
                .reading("itpm:x")
                .map(|r| r.utilization),
            Some(0.4)
        );

        let moved = state.record_sample(
            "a",
            UtilizationSample {
                observed_at: 3_000,
                ..Default::default()
            }
            .with("itpm:x", reading(0.1, 3_000)),
            3_000,
        );
        assert!(!moved.moved.is_empty());
        assert_eq!(
            state
                .sample("a")
                .unwrap()
                .reading("itpm:x")
                .map(|r| r.utilization),
            Some(0.1)
        );
    }

    #[test]
    fn a_bucket_window_past_its_ttl_leaves_at_the_purge_and_the_oldest_leaves_at_the_bound() {
        let reading = |observed_at: i64| WindowReading {
            utilization: 0.5,
            reset: None,
            observed_at,
            source: WindowSource::Head,
            plan: None,
            tier: None,
        };
        // The account is present, so only the bucket cut can empty its map.
        let snapshot = RegistrySnapshot::from_load(
            phoebis_store::RegistryLoad {
                accounts: vec![phoebis_store::AccountRow::for_tests(
                    "a",
                    AccountKind::ApiKey,
                )],
                ..Default::default()
            },
            [0; 32],
            0,
            1,
        );
        let now = 20_000 + BUCKET_TTL_MS;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        // Seeded into the map directly: the insert bound alone would keep 64 of them.
        let sample = state.samples.entry("a".into()).or_default();
        for i in 0..10_000_i64 {
            let prefix = ["itpm", "otpm", "rpm"][(i % 3) as usize];
            sample
                .windows
                .insert(format!("{prefix}:model-{i}"), reading(1_000 + i));
        }
        sample.windows.insert(FAST_INPUT.into(), reading(1_000));
        sample.windows.insert(FAST_OUTPUT.into(), reading(1_000));
        sample.windows.insert(FIVE_HOUR.into(), reading(1_000));
        sample.windows.insert("rpm:live".into(), reading(now - 1));
        state.purge(&snapshot, now);
        let windows = &state.sample("a").unwrap().windows;
        assert_eq!(windows.len(), 2, "every expired bucket left");
        assert_eq!(
            windows.keys().map(String::as_str).collect::<Vec<_>>(),
            [FIVE_HOUR, "rpm:live"],
            "the live bucket and the plan window stayed"
        );

        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            UtilizationSample::default().with(FIVE_HOUR, reading(1_000)),
            1_000,
        );
        for i in 0..MAX_BUCKETS_PER_ACCOUNT as i64 {
            state.record_sample(
                "a",
                UtilizationSample::default().with(&format!("rpm:model-{i}"), reading(2_000 + i)),
                2_000 + i,
            );
        }
        state.record_sample(
            "a",
            UtilizationSample::default().with("rpm:model-64", reading(3_000)),
            3_000,
        );
        let sample = state.sample("a").unwrap();
        assert!(
            sample.reading("rpm:model-0").is_none(),
            "the oldest bucket left"
        );
        assert!(sample.reading("rpm:model-1").is_some());
        assert!(sample.reading("rpm:model-64").is_some());
        assert!(
            sample.reading(FIVE_HOUR).is_some(),
            "a plan window never counts toward the bound, however old"
        );
        assert_eq!(sample.windows.len(), MAX_BUCKETS_PER_ACCOUNT + 1);
    }

    #[test]
    fn a_bucket_past_its_reset_is_refunded_and_a_bucket_without_a_reset_lives_a_minute() {
        let sample = UtilizationSample {
            observed_at: 1_000,
            ..Default::default()
        }
        .with(
            "itpm:x",
            WindowReading {
                utilization: 0.9,
                reset: Some(1_400),
                observed_at: 1_000,
                source: WindowSource::Head,
                plan: None,
                tier: None,
            },
        )
        .with(
            "itpm:y",
            WindowReading {
                utilization: 0.3,
                reset: None,
                observed_at: 1_000,
                source: WindowSource::Head,
                plan: None,
                tier: None,
            },
        );
        assert_eq!(
            sample.worst_bucket(1_300).map(|r| r.utilization),
            Some(0.9),
            "x stands and is worse than y before its reset"
        );
        assert_eq!(
            sample.worst_bucket(1_500).map(|r| r.utilization),
            Some(0.3),
            "past x's reset it is refunded, so y answers as the worst bucket standing"
        );
        assert_eq!(
            sample
                .worst_bucket(1_000 + BUCKET_LIFE_MS - 1)
                .map(|r| r.utilization),
            Some(0.3),
            "y names no reset and stands for a minute"
        );
        assert_eq!(
            sample.worst_bucket(1_000 + BUCKET_LIFE_MS),
            None,
            "a minute after y was read nothing stands"
        );
    }

    const CLOSE: f64 = 1e-9;

    fn read(state: &mut RoutingState, window: &str, utilization: f64, reset: Option<i64>, at: i64) {
        state.record_sample(
            "a",
            UtilizationSample {
                observed_at: at,
                ..Default::default()
            }
            .with(
                window,
                WindowReading {
                    utilization,
                    reset,
                    observed_at: at,
                    source: WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            at,
        );
    }

    fn utilization(state: &RoutingState, window: &str, now: i64) -> f64 {
        state
            .predicted("a", window, now)
            .expect("the account holds a reading of the window")
            .utilization
    }

    #[test]
    fn a_weekly_reading_past_its_reset_reads_zero_with_the_reset_advanced_by_whole_weeks() {
        let reset = 10 * WEEK_MS;
        let observed_at = reset - HOUR_MS;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        read(&mut state, SEVEN_DAY, 0.8, Some(reset), observed_at);
        read(&mut state, SEVEN_DAY_FABLE, 0.9, Some(reset), observed_at);
        for (weeks, now) in [
            (0, reset + 5),
            (1, reset + WEEK_MS + 5),
            (3, reset + 3 * WEEK_MS + 5),
        ] {
            for window in [SEVEN_DAY, SEVEN_DAY_FABLE] {
                assert_eq!(
                    state.predicted("a", window, now),
                    Some(WindowReading {
                        utilization: 0.0,
                        reset: Some(reset + (weeks + 1) * WEEK_MS),
                        observed_at,
                        source: WindowSource::Predicted,
                        plan: None,
                        tier: None,
                    }),
                    "{window} past its reset by {weeks} whole weeks"
                );
            }
        }
    }

    #[test]
    fn a_five_hour_reading_past_its_reset_reads_zero_with_no_successor() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        read(&mut state, FIVE_HOUR, 0.5, Some(5_000), 1_000);
        state.charge("a", 3_000, &[(FIVE_HOUR, 0.25), (SEVEN_DAY, 0.0)]);
        assert!((utilization(&state, FIVE_HOUR, 4_000) - 0.75).abs() < CLOSE);
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 5_000),
            Some(WindowReading {
                utilization: 0.0,
                reset: None,
                observed_at: 1_000,
                source: WindowSource::Predicted,
                plan: None,
                tier: None,
            }),
            "at the reset the window reads zero, and the next reading names the reset after it"
        );
        state.charge("a", 6_000, &[(FIVE_HOUR, 0.125), (SEVEN_DAY, 0.0)]);
        assert!(
            (utilization(&state, FIVE_HOUR, 7_000) - 0.125).abs() < CLOSE,
            "a request completed since the reset counts, and the one before it does not"
        );
    }

    #[test]
    fn a_reading_before_its_reset_adds_the_routers_own_share_and_a_later_reading_drops_it() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        read(&mut state, FIVE_HOUR, 0.5, Some(HOUR_MS), 1_000);
        read(&mut state, SEVEN_DAY, 0.3, Some(WEEK_MS), 1_000);
        state.charge("a", 2_000, &[(FIVE_HOUR, 0.1), (SEVEN_DAY, 0.1)]);
        assert!((utilization(&state, FIVE_HOUR, 3_000) - 0.6).abs() < CLOSE);
        let moved = state.record_sample(
            "a",
            UtilizationSample {
                observed_at: 2_500,
                ..Default::default()
            }
            .with(
                FIVE_HOUR,
                WindowReading {
                    utilization: 0.55,
                    reset: Some(HOUR_MS),
                    observed_at: 2_500,
                    source: WindowSource::Head,
                    plan: None,
                    tier: None,
                },
            ),
            2_500,
        );
        assert_eq!(moved.moved, vec![FIVE_HOUR.to_string()]);
        assert!(
            (utilization(&state, FIVE_HOUR, 3_000) - 0.55).abs() < CLOSE,
            "the newer reading carries the charge, so the charge is gone"
        );
        assert!(
            (utilization(&state, SEVEN_DAY, 3_000) - 0.4).abs() < CLOSE,
            "the 7-day window read nothing newer and keeps it"
        );
        state.charge("a", 2_600, &[(FIVE_HOUR, 0.1), (SEVEN_DAY, 0.1)]);
        assert!(
            (utilization(&state, FIVE_HOUR, 3_000) - 0.65).abs() < CLOSE,
            "a charge after the reading reads on top of it"
        );
    }

    #[test]
    fn a_reading_without_a_reset_holds_as_read_until_the_next() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        read(&mut state, FIVE_HOUR, 0.7, None, 1_000);
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 1_000 + 3 * WEEK_MS),
            Some(WindowReading {
                utilization: 0.7,
                reset: None,
                observed_at: 1_000,
                source: WindowSource::Head,
                plan: None,
                tier: None,
            }),
            "no reset named: the reading stands however old it is"
        );
        read(&mut state, FIVE_HOUR, 0.2, None, 2_000);
        assert!((utilization(&state, FIVE_HOUR, 1_000 + 3 * WEEK_MS) - 0.2).abs() < CLOSE);
    }

    #[test]
    fn a_reading_restored_at_start_reads_stored_and_a_charge_turns_it_predicted() {
        let mut state = RoutingState::from_load(RoutingLoad {
            windows: vec![phoebis_store::WindowRow {
                account_id: "a".into(),
                incarnation: 1,
                observed_at: 1_000,
                plan: None,
                reset: Some(HOUR_MS),
                tier: None,
                utilization: 0.5,
                window: FIVE_HOUR.into(),
            }],
            ..RoutingLoad::default()
        });
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 2_000),
            Some(WindowReading {
                utilization: 0.5,
                reset: Some(HOUR_MS),
                observed_at: 1_000,
                source: WindowSource::Stored,
                plan: None,
                tier: None,
            }),
            "the registry keeps no origin, and nothing has moved the restored reading"
        );
        state.charge("a", 3_000, &[(FIVE_HOUR, 0.25)]);
        let moved = state
            .predicted("a", FIVE_HOUR, 4_000)
            .expect("the account holds a reading of the window");
        assert_eq!(
            moved.source,
            WindowSource::Predicted,
            "the router's own use since the reading moved it"
        );
        assert!((moved.utilization - 0.75).abs() < CLOSE);
    }

    #[test]
    fn a_reading_past_its_reset_is_predicted_from_the_router_s_own_use() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            UtilizationSample {
                observed_at: 1_000,
                poll: true,
                ..Default::default()
            }
            .with(
                FIVE_HOUR,
                WindowReading {
                    utilization: 0.5,
                    reset: Some(5_000),
                    observed_at: 1_000,
                    source: WindowSource::Poll,
                    plan: None,
                    tier: None,
                },
            ),
            1_000,
        );
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 4_000).map(|r| r.source),
            Some(WindowSource::Poll),
            "before its reset, with nothing charged, the reading stands as the poll read it"
        );
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 5_000),
            Some(WindowReading {
                utilization: 0.0,
                reset: None,
                observed_at: 1_000,
                source: WindowSource::Predicted,
                plan: None,
                tier: None,
            }),
            "at the reset the window reads zero, the router's own figure"
        );
        state.charge("a", 6_000, &[(FIVE_HOUR, 0.125)]);
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 7_000),
            Some(WindowReading {
                utilization: 0.125,
                reset: None,
                observed_at: 1_000,
                source: WindowSource::Predicted,
                plan: None,
                tier: None,
            }),
            "past the reset the window reads the share completed since it"
        );
    }

    #[test]
    fn the_fast_lane_rule_passes_a_plan_window_row_for_a_fast_request_alone() {
        const MODEL: &str = "claude-opus-5-5";
        let own_model = CooldownScope::Model(MODEL.into());
        for fast in [false, true] {
            for plan in [FIVE_HOUR, SEVEN_DAY, "seven_day_opus"] {
                assert_eq!(
                    cooldown_holds(&CooldownScope::Account, plan, MODEL, fast),
                    !fast,
                    "an account row at {plan}, fast {fast}"
                );
            }
            assert!(
                cooldown_holds(&CooldownScope::Account, "retry_after", MODEL, fast),
                "an account row no plan window names, fast {fast}"
            );
            assert_eq!(
                cooldown_holds(&CooldownScope::Fast, "fast", MODEL, fast),
                fast,
                "the fast lane's own row"
            );
            assert_eq!(
                cooldown_holds(&CooldownScope::FastCredits, "out_of_credits", MODEL, fast),
                fast,
                "the fast lane's credits row"
            );
            assert!(
                cooldown_holds(&own_model, "retry_after", MODEL, fast),
                "the model's own row, fast {fast}"
            );
            assert!(
                !cooldown_holds(
                    &CooldownScope::Model("claude-sonnet-5".into()),
                    "retry_after",
                    MODEL,
                    fast
                ),
                "another model's row, fast {fast}"
            );
        }
        assert!(!is_plan_window("retry_after") && !is_plan_window("overage"));

        let mut state = RoutingState::from_load(RoutingLoad::default());
        let row = |scope: &str, until: i64, window: &str| CooldownRow {
            account_id: "a".into(),
            scope: CooldownScope::parse(scope).unwrap(),
            until,
            set_at: 0,
            reason: "rate_limit".into(),
            window: window.into(),
            source_request_id: None,
            incarnation: 1,
            spend_share: None,
        };
        state.record_cooldown(row("account", 5_000, FIVE_HOUR));
        state.record_cooldown(row("fast", 3_000, "fast"));
        state.record_cooldown(row(&own_model.to_string(), 4_000, "retry_after"));
        let until = |fast: bool| {
            state
                .blocking_cooldown("a", MODEL, 1_000, fast)
                .map(|r| r.until)
        };
        assert_eq!(
            until(false),
            state.cooldown("a", MODEL, 1_000).map(|r| r.until),
            "a standard request reads what the model's cooldown reads"
        );
        assert_eq!(until(false), Some(5_000));
        assert_eq!(
            until(true),
            Some(4_000),
            "a fast request passes the plan window and reads the later of the fast and the model row"
        );
        state.record_cooldown(row("fast_credits", 4_500, "out_of_credits"));
        let until = |fast: bool| {
            state
                .blocking_cooldown("a", MODEL, 1_000, fast)
                .map(|r| r.until)
        };
        assert_eq!(
            (until(false), until(true)),
            (Some(5_000), Some(4_500)),
            "the credits row holds a fast request alone, beside the fast lane's rate limit"
        );
    }

    #[test]
    fn a_model_row_recovers_on_its_models_own_week_whatever_window_the_row_names() {
        let row = |window: &str| CooldownRow {
            account_id: "a".into(),
            scope: CooldownScope::Model("claude-fable-5-1".into()),
            until: 10_000,
            set_at: 1_000,
            reason: "rate_limit".into(),
            window: window.into(),
            source_request_id: None,
            incarnation: 1,
            spend_share: None,
        };
        let sample = |readings: &[(&str, f64)]| {
            readings.iter().fold(
                UtilizationSample {
                    observed_at: 2_000,
                    ..Default::default()
                },
                |sample, (window, utilization)| {
                    sample.with(
                        window,
                        WindowReading {
                            utilization: *utilization,
                            reset: None,
                            observed_at: 2_000,
                            source: WindowSource::Head,
                            plan: None,
                            tier: None,
                        },
                    )
                },
            )
        };
        let recovered = |state: &RoutingState, readings: &[(&str, f64)]| {
            state
                .recovered_cooldowns("a", false, &sample(readings), 3_000)
                .into_iter()
                .map(|r| r.scope.to_string())
                .collect::<Vec<_>>()
        };
        // The spend cap's row keeps the upstream's claim, which names no family's week.
        for window in ["seven_day_overage_included", SEVEN_DAY_FABLE] {
            let mut state = RoutingState::from_load(RoutingLoad::default());
            state.record_cooldown(row(window));
            assert_eq!(
                recovered(&state, &[(SEVEN_DAY_FABLE, 0.5)]),
                ["model:claude-fable-5-1"],
                "the Fable week has allowance again, whatever the row's window {window} says"
            );
            assert!(
                recovered(&state, &[(SEVEN_DAY, 0.5)]).is_empty(),
                "a shared week under 1.0 does not recover the model's row, window {window}"
            );
        }
        // Under the spend cap's own key alone: a row naming the Fable week reads one key for both readings.
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_cooldown(row("seven_day_overage_included"));
        assert!(
            recovered(
                &state,
                &[("seven_day_overage_included", 0.5), (SEVEN_DAY_FABLE, 1.0)]
            )
            .is_empty(),
            "a reading under the row's window text says nothing while the Fable week stays spent"
        );
    }

    #[test]
    fn a_representative_claim_recovers_on_the_shared_windows_of_the_accounts_set() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample("a", sampled(&[SEVEN_DAY], 1.0, 500, true), 500);
        state.record_cooldown(CooldownRow {
            account_id: "a".into(),
            scope: CooldownScope::Account,
            until: 10_000,
            set_at: 1_000,
            reason: "rate_limit".into(),
            window: "seven_day_opus".into(),
            source_request_id: None,
            incarnation: 1,
            spend_share: None,
        });
        let poll = sampled(&[SEVEN_DAY], 0.5, 2_000, true);
        state.record_sample("a", poll.clone(), 2_000);
        assert_eq!(
            state
                .recovered_cooldowns("a", false, &poll, 3_000)
                .into_iter()
                .map(|row| row.scope.to_string())
                .collect::<Vec<_>>(),
            ["account"],
            "the account's one shared window has allowance again, and it has no 5-hour window to wait for"
        );
    }

    #[test]
    fn a_five_hour_claim_on_an_account_whose_set_dropped_the_window_recovers_once_its_week_reads_under_one(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample("a", sampled(&[FIVE_HOUR, SEVEN_DAY], 1.0, 500, true), 500);
        state.record_cooldown(CooldownRow {
            account_id: "a".into(),
            scope: CooldownScope::Account,
            until: 10_000,
            set_at: 1_000,
            reason: "rate_limit".into(),
            window: FIVE_HOUR.into(),
            source_request_id: None,
            incarnation: 1,
            spend_share: None,
        });
        let recovered = |state: &mut RoutingState, poll: UtilizationSample| {
            state.record_sample("a", poll.clone(), poll.observed_at);
            state
                .recovered_cooldowns("a", false, &poll, 3_000)
                .into_iter()
                .map(|row| row.scope.to_string())
                .collect::<Vec<_>>()
        };
        // The polls after the rejection carry no 5-hour window, so the set drops it and no reading of it comes.
        assert!(
            recovered(&mut state, sampled(&[SEVEN_DAY], 1.0, 2_000, true)).is_empty(),
            "the week the set still has reads spent"
        );
        assert_eq!(
            recovered(&mut state, sampled(&[SEVEN_DAY], 0.5, 2_500, true)),
            ["account"],
            "the claim recovers once the week the set still has reads under 1.0"
        );
    }

    /// A booking on `account` under `attempt`, standing from `booked_at` to `expires_at`.
    fn reservation(
        account: &str,
        attempt: u32,
        pin: Option<PinKey>,
        rewrite: &[(&str, f64)],
        burn: &[(&str, f64)],
        booked_at: i64,
        expires_at: i64,
    ) -> Reservation {
        let map = |entries: &[(&str, f64)]| -> BTreeMap<String, f64> {
            entries.iter().map(|(w, s)| (w.to_string(), *s)).collect()
        };
        Reservation {
            account_id: account.into(),
            attempt,
            pin,
            model: "m".into(),
            entrypoint: None,
            booked_at,
            rewrite: map(rewrite),
            burn: map(burn),
            expires_at,
        }
    }

    /// A head's reading of the 5-hour window alone, with no reset.
    fn five_hour_reading(utilization: f64, observed_at: i64) -> UtilizationSample {
        UtilizationSample::default().with(
            FIVE_HOUR,
            WindowReading {
                utilization,
                reset: None,
                observed_at,
                source: WindowSource::Head,
                plan: None,
                tier: None,
            },
        )
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    /// `burn.input` priced a millionth of the 5-hour window and a ten-millionth of every other window per token a
    /// second, whatever the tier or the model.
    fn input_rates() -> SharePricer {
        SharePricer::default().with_rate(|window, _, _, _, burn, _| {
            Some(if window == FIVE_HOUR {
                burn.input * 1e-6
            } else {
                burn.input * 1e-7
            })
        })
    }

    #[test]
    fn the_default_pricer_prices_no_equivalent() {
        assert_eq!(
            SharePricer::default().equivalent(SEVEN_DAY, None, "m", PinUsage::default(), 0),
            None
        );
    }

    #[test]
    fn a_reservation_counts_in_the_prediction_until_it_is_released_and_a_second_booking_replaces_the_first(
    ) {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample("a", five_hour_reading(0.5, 1_000), 1_000);
        state.record_sample("b", five_hour_reading(0.2, 1_000), 1_000);
        let five_hour = |state: &RoutingState, account: &str| {
            state
                .predicted(account, FIVE_HOUR, 2_000)
                .expect("a reading")
        };
        let booking = |account: &str, attempt: u32| {
            reservation(
                account,
                attempt,
                None,
                &[(FIVE_HOUR, 0.1)],
                &[],
                2_000,
                3_000,
            )
        };
        state.book_reservation("r", booking("a", 1));
        let raised = five_hour(&state, "a");
        assert!(
            close(raised.utilization, 0.6) && raised.source == WindowSource::Predicted,
            "the booking's rewrite joins the reading and names the prediction: {raised:?}"
        );
        assert!(state.release_reservation("r").is_some());
        let back = five_hour(&state, "a");
        assert!(
            close(back.utilization, 0.5) && back.source == WindowSource::Head,
            "the reading returns once the booking leaves: {back:?}"
        );
        state.book_reservation("r", booking("a", 1));
        assert!(state.release_reservation("r").is_some());
        state.charge("a", 2_500, &[(FIVE_HOUR, 0.08)]);
        assert!(
            close(five_hour(&state, "a").utilization, 0.58),
            "the charge alone, the released booking gone"
        );
        assert!(!state.reservations.contains_key("r") && state.release_reservation("r").is_none());
        state.book_reservation("r", booking("a", 1));
        state.book_reservation("r", booking("b", 2));
        let booked = state
            .reservations
            .get("r")
            .expect("one booking under the request");
        assert_eq!(
            (booked.account_id.as_str(), booked.attempt),
            ("b", 2),
            "a failover's selection replaces the booking under the request id"
        );
        assert_eq!(state.reserved("a", FIVE_HOUR), 0.0);
        assert!(close(state.reserved("b", FIVE_HOUR), 0.1));
        assert!(!state.reservations.values().any(|r| r.account_id == "a"));
        assert_eq!(
            state
                .reservations
                .values()
                .filter(|r| r.account_id == "b")
                .count(),
            1
        );
    }

    #[test]
    fn expired_reservations_leave_at_their_instant_and_a_restart_loads_none() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.book_reservation(
            "r1",
            reservation("a", 1, None, &[(FIVE_HOUR, 0.1)], &[], 0, 10),
        );
        state.book_reservation(
            "r2",
            reservation("a", 1, None, &[(FIVE_HOUR, 0.1)], &[], 0, 20),
        );
        let expired = state.expire_reservations(15);
        assert_eq!(
            expired
                .iter()
                .map(|(id, _)| id.as_str())
                .collect::<Vec<_>>(),
            ["r1"]
        );
        assert!(!state.reservations.contains_key("r1") && state.reservations.contains_key("r2"));
        let mut loaded = RoutingState::from_load(RoutingLoad {
            pins: vec![burning("s", 1.0).0],
            ..RoutingLoad::default()
        });
        assert!(
            !loaded.reservations.values().any(|r| r.account_id == "a")
                && loaded.expire_reservations(i64::MAX).is_empty(),
            "a load carries no booking"
        );
    }

    #[test]
    fn burn_shares_prices_each_kept_pin_per_window_leaves_a_reserved_pin_out_and_adds_the_reservations_burn(
    ) {
        let (heavy, _) = burning("heavy", 40_000.0);
        let (light, _) = burning("light", 10_000.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![heavy, light.clone()],
            ..RoutingLoad::default()
        });
        state.set_share(input_rates());
        state.book_reservation(
            "r",
            reservation("a", 1, Some(light.key()), &[], &[(FIVE_HOUR, 0.002)], 0, 10),
        );
        let shares = state.burn_shares("a", &|_| true, "t", 0, 1_800_000);
        assert_eq!(
            shares.keys().map(String::as_str).collect::<Vec<_>>(),
            [FIVE_HOUR, SEVEN_DAY]
        );
        assert!(
            close(shares[FIVE_HOUR], 0.04 + 0.002),
            "the heavy pin priced, the reserved light pin left out, the booking's burn added: {shares:?}"
        );
        assert!(close(shares[SEVEN_DAY], 0.004), "{shares:?}");
        assert!(state.release_reservation("r").is_some());
        state.set_share(SharePricer::default().with_rate(|_, _, _, _, _, _| None));
        assert!(
            state
                .burn_shares("a", &|_| true, "t", 0, 1_800_000)
                .is_empty(),
            "an unpriced pin adds nothing"
        );
    }

    #[test]
    fn burn_shares_decays_a_pins_share_from_its_last_fold_by_the_average_constant() {
        // One pin folded one average constant ago: its share reads as stored times e to the minus one.
        let (pin, _) = burning("aging", 10_000.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![PinRow {
                burn_at: Some(0),
                ..pin
            }],
            ..RoutingLoad::default()
        });
        state.set_share(input_rates());
        let shares = state.burn_shares("a", &|_| true, "t", 1_800_000, 1_800_000);
        assert!(
            close(shares[FIVE_HOUR], 0.01 * (-1.0f64).exp()),
            "the share decays by one factor over one constant: {shares:?}"
        );
        let fresh = state.burn_shares("a", &|_| true, "t", 0, 1_800_000);
        assert!(
            close(fresh[FIVE_HOUR], 0.01),
            "no time passed, no decay: {fresh:?}"
        );
    }

    #[test]
    fn a_burn_decays_up_to_thirty_averages_back_and_reads_zero_one_millisecond_later() {
        // Folded at 1 s on an average of 30 min, so 54,001,000 ms is exactly 30 averages after the fold.
        assert_eq!(
            burn_decayed(1.0, Some(1_000), 54_001_000, 1_800_000),
            9.357622968840175e-14,
            "at the cutoff the burn reads e to the minus 30"
        );
        assert_eq!(
            burn_decayed(1.0, Some(1_000), 54_001_001, 1_800_000),
            0.0,
            "past the cutoff the burn reads zero"
        );
    }

    #[test]
    fn a_booking_made_before_the_drop_adds_no_five_hour_burn_after_it() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 1_000, true),
            1_000,
        );
        state.book_reservation(
            "r-1",
            Reservation {
                account_id: "a".into(),
                attempt: 1,
                pin: None,
                model: "m".into(),
                entrypoint: None,
                booked_at: 1_500,
                rewrite: BTreeMap::new(),
                burn: BTreeMap::from([
                    (FIVE_HOUR.to_string(), 0.01),
                    (SEVEN_DAY.to_string(), 0.001),
                ]),
                expires_at: 1_500 + IN_FLIGHT_RECLAIM_MS,
            },
        );
        state.record_sample("a", sampled(&[SEVEN_DAY], 0.5, 2_000, true), 2_000);
        assert_eq!(
            state
                .burn_shares("a", &|_| true, "t", 2_500, 1_800_000)
                .into_keys()
                .collect::<Vec<_>>(),
            [SEVEN_DAY],
            "the booking still in flight burns on the account's one shared window alone"
        );
        assert_eq!(
            state
                .banded_shares("a", &|_| true, "t", 2_500, 1_800_000, 1.0, &|_| Some(
                    2_500 + HOUR_MS
                ))
                .into_keys()
                .collect::<Vec<_>>(),
            [SEVEN_DAY],
            "a horizon on the 5-hour window adds none of the booking's 5-hour burn either"
        );
    }

    /// The start `window_started` reads at `now` from one reading of `window` naming `reset`, observed an hour before
    /// the earlier of the reset and `now`.
    fn started(window: &str, reset: Option<i64>, now: i64) -> Option<i64> {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let observed_at = reset.map_or(now, |reset| reset.min(now)) - HOUR_MS;
        read(&mut state, window, 0.5, reset, observed_at);
        state.window_started("a", window, now)
    }

    #[test]
    fn window_started_reads_the_reset_less_the_length_ahead_the_passed_reset_behind_and_none_without_one(
    ) {
        let now = 10 * WEEK_MS;
        let day = 24 * HOUR_MS;
        let ahead = now + HOUR_MS;
        assert_eq!(
            started(FIVE_HOUR, Some(ahead), now),
            Some(ahead - crate::select::FIVE_HOUR_MS),
            "a 5-hour reset ahead"
        );
        let behind = now - 3_000;
        assert_eq!(
            started(FIVE_HOUR, Some(behind), now),
            Some(behind),
            "a passed 5-hour reset starts the window the next request opened"
        );
        assert_eq!(
            started(FIVE_HOUR, Some(now), now),
            Some(now),
            "a 5-hour reset at now has passed"
        );
        let next_week = now + day;
        assert_eq!(
            started(SEVEN_DAY, Some(next_week), now),
            Some(next_week - WEEK_MS),
            "a weekly reset ahead"
        );
        // A reset nine days behind rolls forward two whole weeks to the first reset after now, and the window started a
        // week before that one.
        let last_week = now - 9 * day;
        assert_eq!(
            started(SEVEN_DAY, Some(last_week), now),
            Some(last_week + 2 * WEEK_MS - WEEK_MS),
            "a passed weekly reset"
        );
        assert_eq!(
            started(FIVE_HOUR, None, now),
            None,
            "a reading naming no reset"
        );
        assert_eq!(
            RoutingState::from_load(RoutingLoad::default()).window_started("a", FIVE_HOUR, now),
            None,
            "an account with no reading"
        );
    }

    #[test]
    fn window_started_reads_a_start_ahead_of_now_for_a_reset_more_than_a_windows_length_ahead() {
        let now = 10 * WEEK_MS;
        let day = 24 * HOUR_MS;
        let reset = now + 9 * HOUR_MS;
        assert_eq!(
            started(FIVE_HOUR, Some(reset), now),
            Some(reset - crate::select::FIVE_HOUR_MS),
            "four hours after now"
        );
        let reset = now + 9 * day;
        assert_eq!(
            started(SEVEN_DAY, Some(reset), now),
            Some(reset - WEEK_MS),
            "two days after now"
        );
        assert_eq!(
            started(FIVE_HOUR, Some(now + crate::select::FIVE_HOUR_MS), now),
            Some(now),
            "a reset exactly a window's length ahead"
        );
    }

    /// The pace key the fold cases arrive under.
    fn paced() -> PinKey {
        PinKey {
            key_id: "k".into(),
            session_id: "s".into(),
            agent_id: "main".into(),
            model: "m".into(),
        }
    }

    #[test]
    fn fold_pace_counts_its_gaps_to_eight_and_holds_the_count_there() {
        const AVERAGE_MS: i64 = 1_800_000;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let read = |state: &RoutingState| {
            let pace = state.pin_pace(&paced()).expect("a pace");
            (pace.gaps, pace.cycle_ms)
        };
        state.fold_pace(&paced(), 0, AVERAGE_MS);
        assert_eq!(
            read(&state),
            (0, None),
            "the first arrival starts the pace with no gap"
        );
        for gap in 1..=8 {
            state.fold_pace(&paced(), i64::from(gap) * 30_000, AVERAGE_MS);
            assert_eq!(read(&state), (gap, Some(30_000.0)), "gap {gap}");
        }
        state.fold_pace(&paced(), 246_000, AVERAGE_MS);
        assert_eq!(
            read(&state),
            (CYCLE_GAPS, Some(27_000.0)),
            "a ninth gap leaves the count at eight and moves the cycle by an eighth"
        );
    }

    #[test]
    fn fold_pace_leaves_the_cycle_and_the_count_standing_over_a_pause() {
        const AVERAGE_MS: i64 = 1_800_000;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let read = |state: &RoutingState| {
            let pace = state.pin_pace(&paced()).expect("a pace");
            (pace.gaps, pace.cycle_ms, pace.dispatched_at)
        };
        for gap in 0..=3 {
            state.fold_pace(&paced(), gap * 30_000, AVERAGE_MS);
        }
        assert_eq!(read(&state), (3, Some(30_000.0), 90_000));
        let paused = 90_000 + AVERAGE_MS;
        state.fold_pace(&paced(), paused, AVERAGE_MS);
        assert_eq!(
            read(&state),
            (3, Some(30_000.0), paused),
            "a gap of the burn average folds nothing and dates the next gap"
        );
        let next = paused + AVERAGE_MS - 1;
        state.fold_pace(&paced(), next, AVERAGE_MS);
        // The mean of the three 30 s gaps and the fourth of 1 799 999 ms: 1 889 999 / 4.
        assert_eq!(
            read(&state),
            (4, Some(472_499.75), next),
            "a gap one millisecond under the burn average folds"
        );
    }

    fn head_mark_of(request_id: &str, attempt: u32, at: i64) -> HeadMark {
        HeadMark {
            request_id: request_id.into(),
            attempt,
            at,
        }
    }

    #[test]
    fn mark_head_replaces_a_standing_mark_with_the_later_request() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.mark_head(&paced(), "r-1", 1, 1_000);
        assert_eq!(
            state.head_mark(&paced()),
            Some(&head_mark_of("r-1", 1, 1_000))
        );
        state.mark_head(&paced(), "r-2", 2, 2_000);
        assert_eq!(
            state.head_mark(&paced()),
            Some(&head_mark_of("r-2", 2, 2_000)),
            "the later landing's request wins, its attempt with it"
        );
    }

    #[test]
    fn clear_head_mark_matches_the_request_and_its_attempt() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.mark_head(&paced(), "r-1", 2, 1_000);
        assert!(!state.clear_head_mark("r-2", None), "another request");
        assert!(
            !state.clear_head_mark("r-1", Some(1)),
            "an earlier leg of the request"
        );
        assert!(state.head_mark(&paced()).is_some(), "the mark stands");
        assert!(state.clear_head_mark("r-1", Some(2)));
        assert_eq!(state.head_mark(&paced()), None);
        state.mark_head(&paced(), "r-1", 3, 2_000);
        assert!(
            state.clear_head_mark("r-1", None),
            "no attempt clears the request's mark whatever its attempt"
        );
        assert!(!state.clear_head_mark("r-1", None), "once cleared");
    }

    #[test]
    fn clear_head_mark_of_clears_the_key() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        assert!(!state.clear_head_mark_of(&paced()));
        state.mark_head(&paced(), "r-1", 1, 1_000);
        assert!(state.clear_head_mark_of(&paced()));
        assert_eq!(state.head_mark(&paced()), None);
    }

    #[test]
    fn take_pin_drops_the_mark() {
        let (pin, _) = burning("s", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.mark_head(&pin.key(), "r-1", 1, 1_000);
        state.remove_pin(&pin.key());
        assert_eq!(state.head_mark(&pin.key()), None);
    }

    #[test]
    fn a_booking_left_on_the_source_by_a_request_in_flight_hides_no_live_pin_on_the_destination() {
        // Two requests share the pin: r1 is placed on a and stays in flight there while r2 fails over to b, where
        // the pin's row now sits, and completes.
        let (pin, _) = burning("shared", 10_000.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.set_share(input_rates());
        state.book_reservation(
            "r1",
            reservation("a", 1, Some(pin.key()), &[], &[(FIVE_HOUR, 0.01)], 0, 10),
        );
        state.remove_pin(&pin.key());
        state.put_pin(PinRow {
            account_id: "b".into(),
            epoch: 2,
            ..pin.clone()
        });
        state.book_reservation(
            "r2",
            reservation("b", 2, Some(pin.key()), &[], &[(FIVE_HOUR, 0.01)], 0, 10),
        );
        assert!(
            state.release_reservation("r2").is_some(),
            "r2's usage releases its booking"
        );
        let on_b = state.burn_shares("b", &|_| true, "t", 0, 1_800_000);
        assert!(
            close(on_b.get(FIVE_HOUR).copied().unwrap_or(0.0), 0.01),
            "b's live pin counts though r1's booking on a names its key: {on_b:?}"
        );
        let on_a = state.burn_shares("a", &|_| true, "t", 0, 1_800_000);
        assert!(
            close(on_a[FIVE_HOUR], 0.01),
            "a carries r1's booking alone: {on_a:?}"
        );
    }

    #[test]
    fn a_rekey_moves_a_bookings_pin_with_the_row_so_the_pin_still_counts_once() {
        let (pin, _) = burning("undated", 10_000.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.set_share(input_rates());
        state.book_reservation(
            "r",
            reservation("a", 1, Some(pin.key()), &[], &[(FIVE_HOUR, 0.01)], 0, 10),
        );
        let (write, _) = state.rekey("m", "m-20260101", 5);
        assert_eq!(
            write.upsert_pins.len(),
            1,
            "the pin moves under the dated id"
        );
        let shares = state.burn_shares("a", &|_| true, "t", 0, 1_800_000);
        assert!(
            close(shares[FIVE_HOUR], 0.01),
            "the booking's burn alone, the rekeyed pin left out: {shares:?}"
        );
        assert_eq!(
            state
                .reservations
                .get("r")
                .and_then(|r| r.pin.as_ref())
                .map(|p| p.model.as_str()),
            Some("m-20260101"),
            "the booking names the pin by its new key"
        );
    }

    #[test]
    fn a_pin_that_leaves_its_account_and_lands_on_another_is_listed_on_the_other_alone() {
        let (pin, _) = burning("s", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.remove_pin(&pin.key());
        let landed = PinRow {
            account_id: "b".into(),
            epoch: 2,
            ..pin
        };
        state.put_pin(landed.clone());
        assert!(
            state.pins_on("a", &|_| true).is_empty(),
            "the account the pin left lists none"
        );
        assert_eq!(state.pins_on("b", &|_| true), vec![&landed]);
    }

    #[test]
    fn a_pin_placed_on_another_account_over_its_standing_row_is_listed_on_that_account_alone() {
        let (pin, _) = burning("s", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        let landed = PinRow {
            account_id: "b".into(),
            epoch: 2,
            ..pin
        };
        state.put_pin(landed.clone());
        assert!(
            state.pins_on("a", &|_| true).is_empty(),
            "the account of the replaced row lists none"
        );
        assert_eq!(state.pins_on("b", &|_| true), vec![&landed]);
    }

    #[test]
    fn a_pin_that_a_resolution_moves_is_listed_on_its_account_under_the_dated_model() {
        let (pin, _) = burning("s", 1.0);
        let mut state = RoutingState::from_load(RoutingLoad {
            pins: vec![pin.clone()],
            ..RoutingLoad::default()
        });
        state.rekey("m", "m-20260101", 5);
        let dated = PinKey {
            model: "m-20260101".into(),
            ..pin.key()
        };
        assert_eq!(
            state
                .pins_on("a", &|_| true)
                .into_iter()
                .map(PinRow::key)
                .collect::<Vec<_>>(),
            vec![dated]
        );
    }

    #[test]
    fn a_models_week_is_a_burn_window_only_for_the_models_that_draw_it() {
        let windows_of = |model: &str| {
            let (pin, _) = burning("s", 1.0);
            let mut state = RoutingState::from_load(RoutingLoad {
                pins: vec![PinRow {
                    model: model.into(),
                    ..pin
                }],
                ..RoutingLoad::default()
            });
            state.set_share(
                SharePricer::default().with_rate(|_, _, _, _, burn, _| Some(burn.input)),
            );
            state
                .burn_shares("a", &|_| true, "t", 0, 1_800_000)
                .into_keys()
                .collect::<Vec<_>>()
        };
        assert_eq!(
            windows_of("claude-fable-5-1"),
            [FIVE_HOUR, SEVEN_DAY, SEVEN_DAY_FABLE],
            "a Fable pin burns its own week beside the shared windows"
        );
        assert_eq!(windows_of("claude-sonnet-5"), [FIVE_HOUR, SEVEN_DAY]);
    }

    #[test]
    fn a_realized_speed_that_is_not_finite_or_not_positive_reads_as_full_speed() {
        for realized in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 0.0, -0.25] {
            assert_eq!(full_speed_unless_positive(realized), 1.0, "{realized}");
        }
        assert_eq!(full_speed_unless_positive(0.25), 0.25);
    }

    #[test]
    fn a_flicker_around_one_inside_the_wait_makes_one_span() {
        const SECOND: i64 = 1_000;
        const MINUTE: i64 = 60 * SECOND;
        const T: i64 = 10 * 3_600_000;
        let read = |factor: f64| SlowDownRead {
            utilization: 0.9,
            horizon: T + 40 * MINUTE,
            reset: Some(T + 40 * MINUTE),
            demand: 0.1 / 3_600.0,
            banded: Banded::flat(0.1 / 3_600.0, T, T + 40 * MINUTE),
            stretch_ms: 10 * MINUTE,
            threshold_ms: 30 * MINUTE,
            factor,
            ramp: 1.0,
            ramped: factor,
            speed: 1.0,
            plan: Vec::new(),
            realized: 1.0,
        };
        let mut state = RoutingState::from_load(RoutingLoad::default());
        for (at, factor) in [
            (T, 0.6),
            (T + MINUTE, 1.0),
            (T + 90 * SECOND, 0.4),
            (T + 2 * MINUTE, 1.0),
        ] {
            state.write_slow_down("p", "a", &read(factor), 1.0, at, 1_800_000);
        }
        assert_eq!(
            state.take_slow_down_edges(T + 2 * MINUTE + SLOW_DOWN_WAIT_MS),
            vec![
                (
                    "p".to_string(),
                    "a".to_string(),
                    SlowDownEdge::Started {
                        factor: 0.6,
                        stretch_ms: 10 * MINUTE,
                        threshold_ms: 30 * MINUTE,
                        demand: read(0.6).demand * 3_600.0,
                        reset: Some(T + 40 * MINUTE),
                    }
                ),
                (
                    "p".to_string(),
                    "a".to_string(),
                    SlowDownEdge::Ended {
                        since: T,
                        duration_ms: 2 * MINUTE,
                        factor_min: 0.4,
                        held_ms: 0,
                        holds: 0,
                    }
                ),
            ],
            "the dip inside the wait continues the span, which ends once at the last return"
        );
        let entry = state.slow_down_state("p", "a").expect("the entry stays");
        assert_eq!(
            (
                entry.slowed_since,
                entry.clear_since,
                entry.factor_min,
                entry.held_ms
            ),
            (None, Some(T + 2 * MINUTE), 1.0, 0),
            "the closed span leaves its figures reset and the return's instant"
        );
        assert!(
            state
                .take_slow_down_edges(T + 2 * MINUTE + SLOW_DOWN_WAIT_MS + MINUTE)
                .is_empty(),
            "a span ends once"
        );
    }

    #[test]
    fn a_dip_once_the_factor_has_read_one_for_the_wait_ends_the_span_and_opens_another() {
        const MINUTE: i64 = 60_000;
        const T: i64 = 10 * 3_600_000;
        let read = |factor: f64| SlowDownRead {
            utilization: 0.9,
            horizon: T + 40 * MINUTE,
            reset: Some(T + 40 * MINUTE),
            demand: 0.1 / 3_600.0,
            banded: Banded::flat(0.1 / 3_600.0, T, T + 40 * MINUTE),
            stretch_ms: 10 * MINUTE,
            threshold_ms: 30 * MINUTE,
            factor,
            ramp: 1.0,
            ramped: factor,
            speed: 1.0,
            plan: Vec::new(),
            realized: 1.0,
        };
        let started = |factor: f64| SlowDownEdge::Started {
            factor,
            stretch_ms: 10 * MINUTE,
            threshold_ms: 30 * MINUTE,
            demand: read(factor).demand * 3_600.0,
            reset: Some(T + 40 * MINUTE),
        };
        let mut state = RoutingState::from_load(RoutingLoad::default());
        // No drain runs between the return and the dip, as when a selection lands before the purge tick after the wait.
        let dip = T + MINUTE + SLOW_DOWN_WAIT_MS;
        for (at, factor) in [(T, 0.6), (T + MINUTE, 1.0), (dip, 0.5)] {
            state.write_slow_down("p", "a", &read(factor), 1.0, at, 1_800_000);
        }
        let edge = |edge: SlowDownEdge| ("p".to_string(), "a".to_string(), edge);
        assert_eq!(
            state.take_slow_down_edges(dip),
            vec![
                edge(started(0.6)),
                edge(SlowDownEdge::Ended {
                    since: T,
                    duration_ms: MINUTE,
                    factor_min: 0.6,
                    held_ms: 0,
                    holds: 0,
                }),
                edge(started(0.5)),
            ],
            "the factor read 1 for the wait, so the span ended at the return and the dip is a span of its own"
        );
        let entry = state.slow_down_state("p", "a").expect("the entry");
        assert_eq!(
            (entry.slowed_since, entry.clear_since, entry.factor_min),
            (Some(dip), None, 0.5)
        );
    }

    /// A registry that holds no pool, so the purge drops every slow-down entry.
    fn no_pools() -> RegistrySnapshot {
        RegistrySnapshot::from_load(phoebis_store::RegistryLoad::default(), [0; 32], 0, 1)
    }

    /// A read of `factor` with nothing over the threshold, for the cases that write an entry and read it back.
    fn read_of(factor: f64) -> SlowDownRead {
        SlowDownRead {
            utilization: 0.9,
            horizon: 3_600_000,
            reset: Some(3_600_000),
            demand: 0.1 / 3_600.0,
            banded: Banded::flat(0.1 / 3_600.0, 0, 3_600_000),
            stretch_ms: 600_000,
            threshold_ms: 1_800_000,
            factor,
            ramp: 1.0,
            ramped: factor,
            speed: 1.0,
            plan: Vec::new(),
            realized: 1.0,
        }
    }

    #[test]
    fn the_speed_folds_toward_the_realized_speed_by_the_time_since_the_last_read_over_the_burn_average(
    ) {
        const AVERAGE_MS: i64 = 1_800_000;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        let first = state.write_slow_down("p", "a", &read_of(0.5), 0.5, 0, AVERAGE_MS);
        assert_eq!(
            first.speed, 0.5,
            "the first write takes the realized speed whole"
        );
        let speed = state
            .write_slow_down("p", "a", &read_of(0.5), 1.0, AVERAGE_MS / 2, AVERAGE_MS)
            .speed;
        // 1 - 0.5 x e^-0.5: the old speed's shortfall of a half under the realized 1, kept at e^-0.5.
        assert!(
            (speed - 0.696_734_670_143_683_3).abs() < 1e-12,
            "half a burn average after the last read keeps e^-0.5 of the old speed: {speed}"
        );
    }

    #[test]
    fn a_span_the_purge_drops_after_a_return_to_one_ends_at_the_return() {
        const MINUTE: i64 = 60_000;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        // The factor returns to 1 a minute in and reads 1 again half a minute later, inside the wait.
        for (at, factor) in [(0, 0.6), (MINUTE, 1.0), (90_000, 1.0)] {
            state.write_slow_down("p", "a", &read_of(factor), 1.0, at, 1_800_000);
        }
        // The pool left the registry, so the purge drops the entry before the wait closes the span.
        state.purge_slow_downs(&no_pools(), 100_000, &HashMap::new());
        let ended: Vec<SlowDownEdge> = state
            .take_slow_down_edges(100_000)
            .into_iter()
            .map(|(_, _, edge)| edge)
            .filter(|edge| matches!(edge, SlowDownEdge::Ended { .. }))
            .collect();
        assert_eq!(
            ended,
            [SlowDownEdge::Ended {
                since: 0,
                duration_ms: MINUTE,
                factor_min: 0.6,
                held_ms: 0,
                holds: 0,
            }],
            "the span ends at the return, not at the last read"
        );
    }

    #[test]
    fn a_span_the_purge_drops_while_the_factor_reads_under_one_ends_at_the_last_read() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        for (at, factor) in [(0, 0.6), (30_000, 0.5)] {
            state.write_slow_down("p", "a", &read_of(factor), 1.0, at, 1_800_000);
        }
        state.purge_slow_downs(&no_pools(), 40_000, &HashMap::new());
        let ended: Vec<SlowDownEdge> = state
            .take_slow_down_edges(40_000)
            .into_iter()
            .map(|(_, _, edge)| edge)
            .filter(|edge| matches!(edge, SlowDownEdge::Ended { .. }))
            .collect();
        assert_eq!(
            ended,
            [SlowDownEdge::Ended {
                since: 0,
                duration_ms: 30_000,
                factor_min: 0.5,
                held_ms: 0,
                holds: 0,
            }],
            "the factor never returned, so the span ends at the entry's last read"
        );
    }

    /// `a`'s entry on `p` as a read naming `reset` writes it at `read_at`.
    fn written(state: &mut RoutingState, reset: Option<i64>, read_at: i64) -> SlowDownState {
        state
            .write_slow_down(
                "p",
                "a",
                &SlowDownRead {
                    reset,
                    ..read_of(0.5)
                },
                1.0,
                read_at,
                1_800_000,
            )
            .clone()
    }

    #[test]
    fn slow_down_stale_reads_the_passed_reset_of_the_entrys_window() {
        const MINUTE: i64 = 60_000;
        const R: i64 = 10 * HOUR_MS;
        let fresh = || RoutingState::from_load(RoutingLoad::default());

        let mut state = fresh();
        read(&mut state, FIVE_HOUR, 0.5, Some(R), R - HOUR_MS);
        let entry = written(&mut state, Some(R), R - 30 * MINUTE);
        assert_eq!(entry.reset, Some(R));
        assert!(
            !state.slow_down_stale("a", &entry, R - MINUTE),
            "its own reset lies ahead under a reading naming it"
        );
        assert!(
            state.slow_down_stale("a", &entry, R + MINUTE),
            "its own reset passed under the reading still naming it"
        );
        read(
            &mut state,
            FIVE_HOUR,
            0.1,
            Some(R + 5 * HOUR_MS),
            R + 2 * MINUTE,
        );
        assert!(
            state.slow_down_stale("a", &entry, R + 3 * MINUTE),
            "its own reset passed under a reading naming the next one ahead"
        );

        // Read in the gap after the reset, before any reading of the new window.
        let mut state = fresh();
        read(&mut state, FIVE_HOUR, 0.5, Some(R), R - HOUR_MS);
        let entry = written(&mut state, None, R + 10 * MINUTE);
        assert_eq!(entry.reset, None);
        assert!(
            !state.slow_down_stale("a", &entry, R + 11 * MINUTE),
            "read after the passed reset the reading names"
        );
        let next = R + 10 * MINUTE + 5 * HOUR_MS;
        read(
            &mut state,
            FIVE_HOUR,
            0.1,
            Some(next),
            R + 10 * MINUTE + 200,
        );
        assert!(
            !state.slow_down_stale("a", &entry, R + 11 * MINUTE),
            "read before the new window's reset, which lies ahead"
        );
        assert!(
            state.slow_down_stale("a", &entry, next),
            "the reading names a later reset that has passed"
        );

        // A head's whole seconds and a poll's milliseconds spell one reset half a second apart: whichever has passed
        // answers.
        let mut state = fresh();
        read(&mut state, FIVE_HOUR, 0.5, Some(R), R - HOUR_MS);
        let entry = written(&mut state, Some(R + 500), R - MINUTE);
        assert_eq!(entry.reset, Some(R + 500));
        assert!(
            state.slow_down_stale("a", &entry, R + 200),
            "the reading's spelling has passed"
        );
        assert!(
            state.slow_down_stale("a", &entry, R + 1_000),
            "both spellings have passed"
        );
        let mut state = fresh();
        let mut poll = sampled(&[FIVE_HOUR], 0.5, R - HOUR_MS, true);
        poll.windows.get_mut(FIVE_HOUR).unwrap().reset = Some(R + 500);
        state.record_sample("a", poll, R - HOUR_MS);
        let entry = written(&mut state, Some(R), R - MINUTE);
        assert_eq!(entry.reset, Some(R));
        assert!(
            state.slow_down_stale("a", &entry, R + 200),
            "the entry's own spelling has passed"
        );
    }

    #[test]
    fn slow_down_stale_reads_the_entrys_own_reset_where_the_reading_names_none() {
        const MINUTE: i64 = 60_000;
        const R: i64 = 10 * HOUR_MS;
        let fresh = || RoutingState::from_load(RoutingLoad::default());

        // A poll of an idle window names no reset, and its reading replaces the one that named the passed reset.
        let mut state = fresh();
        read(&mut state, FIVE_HOUR, 0.5, Some(R), R - HOUR_MS);
        let entry = written(&mut state, Some(R), R - 30 * MINUTE);
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR], 0.0, R + MINUTE, true),
            R + MINUTE,
        );
        assert!(
            state.slow_down_stale("a", &entry, R + 2 * MINUTE),
            "its own reset passed under a reading naming none"
        );

        let mut state = fresh();
        read(&mut state, FIVE_HOUR, 0.0, None, R - HOUR_MS);
        let entry = written(&mut state, None, R - 30 * MINUTE);
        assert!(
            !state.slow_down_stale("a", &entry, R + MINUTE),
            "neither the reading nor the entry names a reset"
        );
    }

    /// `a`'s sample at `at` reading each of `windows` at `utilization`, a clean poll's where `poll` is set.
    fn sampled(windows: &[&str], utilization: f64, at: i64, poll: bool) -> UtilizationSample {
        windows.iter().fold(
            UtilizationSample {
                observed_at: at,
                poll,
                ..Default::default()
            },
            |sample, window| {
                sample.with(
                    window,
                    WindowReading {
                        utilization,
                        reset: None,
                        observed_at: at,
                        source: if poll {
                            WindowSource::Poll
                        } else {
                            WindowSource::Head
                        },
                        plan: None,
                        tier: None,
                    },
                )
            },
        )
    }

    fn polled(state: &RoutingState) -> (Option<BTreeSet<String>>, Option<i64>) {
        let sample = state.sample("a").expect("a sample was recorded");
        (sample.polled.clone(), sample.polled_at)
    }

    fn set_of(windows: &[&str]) -> Option<BTreeSet<String>> {
        Some(windows.iter().map(|window| window.to_string()).collect())
    }

    #[test]
    fn a_clean_poll_without_five_hour_drops_the_reading_its_charges_and_settles_the_set() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 1_000, true),
            1_000,
        );
        state.charge("a", 1_500, &[(FIVE_HOUR, 0.1), (SEVEN_DAY, 0.1)]);
        let recorded = state.record_sample("a", sampled(&[SEVEN_DAY], 0.6, 2_000, true), 2_000);
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 2_000),
            None,
            "the poll carried no 5-hour window, so the reading left"
        );
        assert_eq!(polled(&state), (set_of(&[SEVEN_DAY]), Some(2_000)));
        assert_eq!(recorded.dropped, [FIVE_HOUR]);
        // A restoring reading taken before the charge would carry the charge, had the drop kept it.
        let mut restore = sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 3_000, true);
        restore.windows.get_mut(FIVE_HOUR).unwrap().observed_at = 1_200;
        state.record_sample("a", restore, 3_000);
        assert_eq!(
            state
                .predicted("a", FIVE_HOUR, 3_000)
                .map(|r| r.utilization),
            Some(0.5),
            "the window's charges left with its reading"
        );
    }

    #[test]
    fn a_head_drops_nothing_and_lands_no_shared_window_the_set_lacks() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 1_000, false),
            1_000,
        );
        state.record_sample("a", sampled(&[SEVEN_DAY], 0.6, 2_000, false), 2_000);
        assert_eq!(polled(&state), (None, None), "a head never settles the set");
        assert!(
            state.predicted("a", FIVE_HOUR, 2_000).is_some(),
            "a head carries some windows only, so the 5-hour reading stands"
        );

        state.record_sample("a", sampled(&[SEVEN_DAY], 0.6, 3_000, true), 3_000);
        let recorded = state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 1.0, 4_000, false),
            4_000,
        );
        assert_eq!(
            state.predicted("a", FIVE_HOUR, 4_000),
            None,
            "the set the poll named bounds what a head lands"
        );
        assert_eq!(
            recorded.moved,
            [SEVEN_DAY],
            "the set's own window still lands"
        );
    }

    #[test]
    fn a_later_poll_with_five_hour_restores_the_window_to_the_set() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 1_000, true),
            1_000,
        );
        state.record_sample("a", sampled(&[SEVEN_DAY], 0.6, 2_000, true), 2_000);
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.2, 3_000, true),
            3_000,
        );
        assert_eq!(
            state
                .predicted("a", FIVE_HOUR, 3_000)
                .map(|r| r.utilization),
            Some(0.2),
            "the poll that carries the window lands its reading"
        );
        assert_eq!(
            polled(&state),
            (set_of(&[FIVE_HOUR, SEVEN_DAY]), Some(3_000))
        );
    }

    #[test]
    fn an_older_poll_after_a_newer_one_neither_drops_a_window_nor_rewrites_the_set() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample("a", sampled(&[SEVEN_DAY_FABLE], 0.3, 500, true), 500);
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 2_000, true),
            2_000,
        );
        state.record_sample(
            "a",
            sampled(&[SEVEN_DAY, SEVEN_DAY_FABLE], 0.7, 1_000, true),
            2_100,
        );
        assert_eq!(
            state
                .predicted("a", FIVE_HOUR, 2_100)
                .map(|r| r.utilization),
            Some(0.5),
            "the newer poll carried the 5-hour window"
        );
        assert_eq!(
            polled(&state),
            (set_of(&[FIVE_HOUR, SEVEN_DAY]), Some(2_000))
        );
        assert_eq!(
            state
                .predicted("a", SEVEN_DAY_FABLE, 2_100)
                .map(|r| r.utilization),
            Some(0.7),
            "a reading newer than the stored one lands by its own age"
        );
    }

    #[test]
    fn a_poll_carrying_no_shared_window_drops_nothing_and_leaves_the_set() {
        let mut state = RoutingState::from_load(RoutingLoad::default());
        state.record_sample(
            "a",
            sampled(&[FIVE_HOUR, SEVEN_DAY], 0.5, 1_000, true),
            1_000,
        );
        let before = polled(&state);
        state.record_sample("a", sampled(&[SEVEN_DAY_FABLE], 0.4, 3_000, true), 3_000);
        assert_eq!(
            state
                .predicted("a", FIVE_HOUR, 3_000)
                .map(|r| r.utilization),
            Some(0.5),
            "a body with no shared window is no reading of the shared windows"
        );
        assert_eq!(polled(&state), before);
    }

    #[test]
    fn a_clean_poll_without_five_hour_ends_the_accounts_slow_down_entries_at_the_drop() {
        const MINUTE: i64 = 60_000;
        const R: i64 = 10 * HOUR_MS;
        let mut state = RoutingState::from_load(RoutingLoad::default());
        read(&mut state, FIVE_HOUR, 0.5, Some(R), R - HOUR_MS);
        read(&mut state, SEVEN_DAY, 0.5, Some(R + WEEK_MS), R - HOUR_MS);
        let entry = written(&mut state, Some(R), R - 30 * MINUTE);
        let at = R - 20 * MINUTE;
        state.record_sample("a", sampled(&[SEVEN_DAY], 0.5, at, true), at);
        assert_eq!(
            state.slow_down_state("p", "a"),
            None,
            "the entry ends at the drop, before its own reset and the purge's hour"
        );
        let ended: Vec<SlowDownEdge> = state
            .take_slow_down_edges(at)
            .into_iter()
            .map(|(_, _, edge)| edge)
            .filter(|edge| matches!(edge, SlowDownEdge::Ended { .. }))
            .collect();
        assert!(
            matches!(ended.as_slice(), [SlowDownEdge::Ended { since, .. }] if Some(*since) == entry.slowed_since),
            "one span ends, from the entry's own start: {ended:?}"
        );
        // An entry with no 5-hour reading under it is one the drop left, and its own reset is its stale test.
        assert!(
            !state.slow_down_stale("a", &entry, R - MINUTE),
            "no reading, and its own reset lies ahead"
        );
        assert!(
            state.slow_down_stale("a", &entry, R + MINUTE),
            "no reading, and its own reset passed"
        );
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "a realized speed is positive and finite")]
    fn the_engine_never_writes_a_realized_speed_that_is_not_positive() {
        let read = SlowDownRead {
            utilization: 0.5,
            horizon: 3_600_000,
            reset: None,
            demand: 0.0,
            banded: Banded::flat(0.0, 0, 3_600_000),
            stretch_ms: 0,
            threshold_ms: 1_800_000,
            factor: 1.0,
            ramp: 1.0,
            ramped: 1.0,
            speed: 1.0,
            plan: Vec::new(),
            realized: 1.0,
        };
        RoutingState::from_load(RoutingLoad::default()).write_slow_down(
            "p",
            "a",
            &read,
            f64::NAN,
            0,
            1_800_000,
        );
    }
}
