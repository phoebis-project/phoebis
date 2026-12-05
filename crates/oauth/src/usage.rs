//! Parses the OAuth usage payload and caches it per account, coalescing concurrent fetches.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use phoebis_profile::Profile;
use phoebis_store::{limit_resets_token, AccountRow, LimitResetsRow, Store};
use phoebis_transport::control::ControlClient;
use phoebis_transport::response::ResponseHead;
use phoebis_transport::TransportError;
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::exchange::{
    claim_request, control_request, instant_ms, json_object, parse_profile, usage_json,
    ControlKind, OauthError, ProfileResponse,
};
use crate::inflight::{spawn_into, InflightMap, Joined};
use crate::limit_resets::{
    fold_claim_answer, grant_states, parse_claim_answer, parse_limit_resets, ClaimAnswer,
    GrantStatus, LimitResets, FABLE_WEEK_SPELLINGS, SEVEN_DAY_FABLE, SEVEN_DAY_OVERAGE_INCLUDED,
};
use crate::manager::{
    retry_after_ms, AccessToken, AcquireError, Clock, CredentialManager, LandedMark,
};
use crate::random;

// A poisoned mutex means a prior panic happened while the cache or in-flight map was being mutated, so the
// bookkeeping can no longer be trusted.
const LOCK_POISONED: &str = "usage service mutex poisoned by a prior panic";

/// A usage response is a small JSON document, so 5 s covers a slow upstream without holding a concurrency
/// slot for long. Each of the two tries of a read runs under it.
const FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// The bound the client puts on a claim's request. Nothing sends a claim twice, so its one answer gets a longer wait
/// than a read's.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(25);

/// How long an unsettled claim's request id goes out again for its grant, counted from the instant its outcome
/// arrived, as the client keeps it.
const REQUEST_ID_REUSE: Duration = Duration::from_secs(600);

/// The longest an account waits out the usage endpoint, whether a `Retry-After` asked for more or the ladder
/// reached it: fifteen minutes, the token refresh's own cap. A 429 that keeps coming keeps the account here
/// rather than parking its readings for a day behind one answer.
pub const BACKOFF_CAP_MS: i64 = 15 * 60 * 1_000;

/// The wait a 429 without `Retry-After` earns, by how many 429s the account has answered in a row; past the
/// ladder every further 429 waits `BACKOFF_CAP_MS`. The ladder starts at two minutes: the endpoint's own limit
/// is per account and per minute, so a one-minute retry met the same answer.
const BACKOFF_LADDER_MS: [i64; 3] = [120_000, 240_000, 480_000];

/// The name a passing fault of the limit resets read carries. Its 429 counts on the hold under `USAGE_ENDPOINT`, so
/// the held answer names the endpoint the hold belongs to.
const LIMIT_RESETS_ENDPOINT: &str = "limit resets";

/// The endpoint names a 429's warning, the held answer and a passing fault carry.
const PROFILE_ENDPOINT: &str = "profile";
const USAGE_ENDPOINT: &str = "usage";

/// The error code of the usage endpoint's 403 to an organization that holds no plan.
const PLAN_REFUSED_CODE: &str = "oauth_not_allowed_for_organization";

/// The standing's last error while the poll sends an account whose plan ended no usage request.
const PLAN_ENDED: &str = "plan ended";

/// The gap in points between a body's two readings of the Fable week past which the poll warns. A wider one would
/// be the first sign of a second model week under the overage-included name.
const FABLE_WEEK_GAP_POINTS: f64 = 3.0;

/// The key a snapshot gives the Fable week, so an answer built from the router's windows reads like one the
/// endpoint gave.
pub const FABLE_WINDOW_KEY: &str = "fable";

/// How an attempt at the usage or the profile endpoint ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PollOutcome {
    Clean,
    Failed,
    RateLimited,
}

/// One account's standing with the endpoint after its last attempt, kept beside the cached snapshot because
/// every caller (the poll, the startup step, the profile refresh, an admin refresh) passes through the service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PollStatus {
    /// The first 429 of the current run of 429s; `None` outside a run.
    pub backoff_since: Option<i64>,
    pub last_attempt_at: i64,
    /// When the windows of the last clean answer were read; `None` until one lands.
    pub last_clean_at: Option<i64>,
    /// The message of the last attempt that was not clean; `None` after a clean one.
    pub last_error: Option<String>,
    pub last_outcome: PollOutcome,
    /// When the account may be asked again; `None` when the next slot may ask it.
    pub next_attempt_at: Option<i64>,
    /// 429s answered in a row, the ladder's step, reset to 0 by a clean answer or the plan-ended pause.
    pub rate_limited_in_a_row: u32,
}

/// One edge of an account's usage backoff, fired where the service moves `CachedEntry.backoff_since`: a run starts
/// on the first 429 of either endpoint (`endpoint` names it) and ends on the next clean usage answer or at the
/// account's plan-ended pause. Called with the cache lock released, after the entry landed, so a hook may take any lock
/// of its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackoffEdge {
    Started {
        account_id: String,
        at: i64,
        endpoint: &'static str,
        /// The status or the error class that opened the run.
        reason: String,
        attempts: u32,
        next_attempt_at: i64,
        /// When the last clean usage answer before the run was read, or `None` when this process read no clean answer.
        last_clean_at: Option<i64>,
    },
    Ended {
        account_id: String,
        at: i64,
        since: i64,
        attempts: u32,
        resumed_at: i64,
        cause: BackoffEndCause,
    },
}

/// What closed a backoff run: the word the `poll_backoff_ended` event's detail carries as `cause`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackoffEndCause {
    /// A clean usage answer, so the poll resumed at `resumed_at`.
    CleanPoll,
    /// The plan-ended pause, so the poll stays paused and `resumed_at` is the pause's instant.
    PlanEnded,
}

impl BackoffEndCause {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CleanPoll => "clean_poll",
            Self::PlanEnded => "plan_ended",
        }
    }
}

pub type BackoffHook = Arc<dyn Fn(BackoffEdge) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct UsageWindow {
    pub key: String,
    pub utilization: Option<f64>,
    pub resets_at: Option<i64>,
}

#[derive(Clone, Debug, serde::Deserialize)]
pub struct ExtraUsage {
    pub is_enabled: bool,
    /// Minor units. The endpoint writes the two amounts with a fraction part at times (`102500.0`), a rounding
    /// artifact of the figure the body's `spend` object carries as an integer, so the parse rounds each to the
    /// nearest minor unit for the readers that store an integer.
    #[serde(default, deserialize_with = "minor_units")]
    pub monthly_limit: Option<i64>,
    #[serde(default, deserialize_with = "minor_units")]
    pub used_credits: Option<i64>,
    pub utilization: Option<f64>,
    pub currency: Option<String>,
    /// The currency's minor-unit exponent, null where the body carries none.
    #[serde(default)]
    pub decimal_places: Option<u8>,
    pub disabled_reason: Option<String>,
}

/// A number with an optional fraction part, rounded to the nearest minor unit. `null` and an absent member read
/// as `None`.
fn minor_units<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<i64>, D::Error> {
    let value: Option<f64> = serde::Deserialize::deserialize(d)?;
    Ok(value.map(|amount| amount.round() as i64))
}

/// The body's `spend` object, the seat's spend against its cap in minor units, as the account view shows it. A
/// `spend` object whose `used` lacks `amount_minor` or `currency`, or whose `exponent` is absent or past `u8`, reads
/// as no `spend` object: the fallback to the extra-usage amounts applies and nothing fails.
#[derive(Clone, Debug, PartialEq)]
pub struct SpendReading {
    pub used_minor: i64,
    /// Null where the body sets no limit: the spend alone, no bar.
    pub limit_minor: Option<i64>,
    pub currency: String,
    pub exponent: u8,
    /// The body's `percent`, or `extra_usage.utilization` for a reading the amounts built, on the percent scale.
    pub percent: Option<f64>,
    /// True where the body's `spend` object gave the reading, false where the extra-usage amounts built it: the
    /// poll's row stores the `spend` columns from the object alone.
    pub from_spend: bool,
}

#[derive(Clone, Debug)]
pub struct UsageSnapshot {
    pub account_id: String,
    pub identity_generation: u64,
    pub fetched_at: i64,
    pub windows: Vec<UsageWindow>,
    pub fable_window: Option<UsageWindow>,
    pub extra_usage: Option<ExtraUsage>,
    pub raw_keys: Vec<String>,
    pub error: Option<String>,
    pub spend: Option<SpendReading>,
    pub fable_week_share: Option<f64>,
}

impl UsageSnapshot {
    /// Whether the snapshot holds a window, the Fable week's included.
    pub fn has_windows(&self) -> bool {
        !self.windows.is_empty() || self.fable_window.is_some()
    }

    /// The windows that read at their limit, under the router's names.
    pub fn windows_at_limit(&self) -> BTreeSet<String> {
        let at_limit =
            |window: &&UsageWindow| window.utilization.is_some_and(|percent| percent >= 100.0);
        let fable = self
            .fable_window
            .iter()
            .filter(at_limit)
            .map(|_| SEVEN_DAY_FABLE.to_string());
        self.windows
            .iter()
            .filter(at_limit)
            .map(|window| window.key.clone())
            .chain(fable)
            .collect()
    }
}

/// What an account's usage standing reads off its latest snapshot, answered without a copy of the snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct LatestStanding {
    pub error: Option<String>,
    pub fetched_at: i64,
    pub has_windows: bool,
}

/// `Clone`, since every caller joined to a limit resets read takes a copy.
#[derive(Clone, Debug, thiserror::Error)]
pub enum UsageError {
    #[error("{0}")]
    Unavailable(String),
    /// The passing fault of a profile read or a limit resets read, displayed as the text its caller logs.
    #[error("{}", .0.text)]
    Fault(PollFault),
}

/// A passing fault of the usage read, the profile read or the limit resets read: any status but 200 and 429 (the
/// usage read's 401 apart), a transport failure, or a limit resets block that does not parse.
#[derive(Clone, Debug, PartialEq)]
pub struct PollFault {
    /// `limit resets`, `profile` or `usage`.
    pub endpoint: &'static str,
    /// The status the endpoint answered, `None` on a transport failure.
    pub status: Option<u16>,
    /// The error text the snapshot records for a usage fault, the profile refresh's for a profile one, and the text
    /// the limit resets read's warning logs for a limit resets one.
    pub text: String,
}

impl PollFault {
    /// Whether the request failed in transport, the fault that carries no status.
    pub fn transport(&self) -> bool {
        self.status.is_none()
    }

    /// The status a fault's warning logs, `transport` for a fault with none.
    pub fn status_text(&self) -> String {
        self.status
            .map_or_else(|| "transport".to_string(), |status| status.to_string())
    }
}

/// Where a bundle stands in the registry: the holder's incarnation and lifecycle generation beside the bundle's own
/// generation, since a recreated id and a reconnected slot both restart the generation at 1 and a figure read alone
/// would match the old holder's bundle. A usage 401 answers it as the credential it refused, the fence the re-pair
/// mark's conditional write compares: the account's lineage at the fetch's start and the acquired token's generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub incarnation: u64,
    pub lifecycle_generation: u64,
    pub credential_generation: u64,
}

impl Refused {
    /// The row's holder and slot at the bundle generation `credential_generation`.
    pub(crate) fn of(account: &AccountRow, credential_generation: u64) -> Refused {
        Identity::of(account).at(credential_generation)
    }

    /// Whether the lineage is the row's holder and slot, at whatever generation.
    pub(crate) fn of_row(&self, account: &AccountRow) -> bool {
        (self.incarnation, self.lifecycle_generation) == account.sign_in()
    }
}

/// What a poll's fetch found beyond its snapshot, handed to the caller that started the fetch or, where that caller
/// left during it, to the first joined caller that reads the answer, so one fetch reports once however many callers
/// joined it.
#[derive(Clone, Debug, PartialEq)]
pub enum PollIssue {
    Fault(PollFault),
    /// A usage 403 whose `error.details.error_code` is `code`, the refusal an organization without a plan answers: the
    /// profile decides whether the plan ended, and the fault stands for a profile that reports one.
    PlanRefused {
        fault: PollFault,
        code: String,
    },
    Unauthorized(Refused),
}

impl PollIssue {
    /// The error text the snapshot records for the issue.
    fn text(&self) -> String {
        match self {
            PollIssue::Fault(fault) | PollIssue::PlanRefused { fault, .. } => fault.text.clone(),
            PollIssue::Unauthorized(_) => status_fault(USAGE_ENDPOINT, 401).text,
        }
    }
}

/// Reads every top-level object with a `utilization` member as a window, keeping its key. `extra_usage`
/// carries a `utilization` of its own but describes purchased credit rather than a quota window, so it is
/// parsed separately. The Fable weekly window comes from the Fable entry of `limits[]` where the body holds
/// one. A top-level window under a spelling of `FABLE_WEEK_SPELLINGS` is the Fable week where `limits` names
/// none, the first in the list's order and under the key `FABLE_WINDOW_KEY`, and no window stands under a
/// spelling. The spend reading comes from the body's `spend` object where it carries the spent amount with
/// its currency and exponent, else from the extra-usage amounts where they carry the used credits, a
/// currency and `decimal_places`, and is none otherwise.
pub fn parse_usage(body: &[u8]) -> Result<ParsedUsage, OauthError> {
    let map = json_object(body, "usage response")?;

    let raw_keys: Vec<String> = map.keys().cloned().collect();

    let mut windows: Vec<UsageWindow> = map
        .iter()
        .filter(|(key, _)| key.as_str() != "extra_usage" && key.as_str() != "limits")
        .filter_map(|(key, value)| window_from_value(key, value))
        .collect();

    let extra_usage = match map.get("extra_usage") {
        Some(Value::Null) | None => None,
        Some(value) => Some(serde_json::from_value(value.clone()).map_err(usage_json)?),
    };
    let spend = spend_reading(map.get("spend"), extra_usage.as_ref());

    // A spelling is the same quota under another name, so leaving it among the windows would show the operator one
    // limit twice.
    let spelled: Vec<UsageWindow> = FABLE_WEEK_SPELLINGS
        .iter()
        .filter_map(|spelling| {
            let index = windows.iter().position(|window| window.key == *spelling)?;
            Some(windows.remove(index))
        })
        .collect();

    let (fable_window, fable_week_share, overage_included) =
        match map.get("limits").and_then(fable_from_limits) {
            Some((index, window)) => (
                Some(window),
                fable_week_share(&map, index),
                spelled
                    .into_iter()
                    .find(|window| window.key == SEVEN_DAY_OVERAGE_INCLUDED),
            ),
            None => (
                spelled.into_iter().next().map(|window| UsageWindow {
                    key: FABLE_WINDOW_KEY.to_string(),
                    ..window
                }),
                None,
                None,
            ),
        };

    Ok(ParsedUsage {
        windows,
        fable_window,
        extra_usage,
        spend,
        raw_keys,
        fable_week_share,
        overage_included,
    })
}

fn spend_reading(spend: Option<&Value>, extra: Option<&ExtraUsage>) -> Option<SpendReading> {
    let from_object = spend.and_then(|spend| {
        let used = spend.get("used")?;
        Some(SpendReading {
            used_minor: used.get("amount_minor").and_then(Value::as_i64)?,
            limit_minor: spend
                .get("limit")
                .and_then(|limit| limit.get("amount_minor"))
                .and_then(Value::as_i64),
            currency: used.get("currency").and_then(Value::as_str)?.to_string(),
            exponent: used
                .get("exponent")
                .and_then(Value::as_u64)
                .and_then(|exponent| u8::try_from(exponent).ok())?,
            percent: spend.get("percent").and_then(Value::as_f64),
            from_spend: true,
        })
    });
    from_object.or_else(|| {
        let extra = extra?;
        Some(SpendReading {
            used_minor: extra.used_credits?,
            limit_minor: extra.monthly_limit,
            currency: extra.currency.clone()?,
            exponent: extra.decimal_places?,
            // The endpoint gives `utilization` on the percent scale, as the `spend` object gives `percent`.
            percent: extra.utilization,
            from_spend: false,
        })
    })
}

fn window_from_value(key: &str, value: &Value) -> Option<UsageWindow> {
    let object = value.as_object()?;
    object.get("utilization")?;
    Some(UsageWindow {
        key: key.to_string(),
        utilization: object.get("utilization").and_then(Value::as_f64),
        resets_at: object.get("resets_at").and_then(instant_ms),
    })
}

fn fable_from_limits(limits: &Value) -> Option<(usize, UsageWindow)> {
    let (index, entry) = limits.as_array()?.iter().enumerate().find(|(_, item)| {
        item.get("kind").and_then(Value::as_str) == Some("weekly_scoped")
            && item
                .get("scope")
                .and_then(|scope| scope.get("model"))
                .and_then(|model| model.get("display_name"))
                .and_then(Value::as_str)
                .is_some_and(|name| name.starts_with("Fable"))
    })?;
    Some((
        index,
        UsageWindow {
            key: FABLE_WINDOW_KEY.to_string(),
            utilization: entry.get("percent").and_then(Value::as_f64),
            resets_at: entry.get("resets_at").and_then(instant_ms),
        },
    ))
}

/// The Fable week's used share of the 7-day window as a fraction of 1, from the share entry that names the
/// Fable week's place in `limits`.
fn fable_week_share(map: &serde_json::Map<String, Value>, limit_index: usize) -> Option<f64> {
    let entry = map
        .get("weekly_scoped_shares")?
        .as_array()?
        .iter()
        .find(|share| {
            share.get("limit_index").and_then(Value::as_u64) == u64::try_from(limit_index).ok()
        })?;
    Some(entry.get("used_percent_of_weekly")?.as_f64()? / 100.0)
}

#[derive(Debug)]
pub struct ParsedUsage {
    pub windows: Vec<UsageWindow>,
    pub fable_window: Option<UsageWindow>,
    pub extra_usage: Option<ExtraUsage>,
    pub spend: Option<SpendReading>,
    pub raw_keys: Vec<String>,
    pub fable_week_share: Option<f64>,
    /// The window under `seven_day_overage_included` that left the list while an entry of `limits` stands as the Fable
    /// week, for the poll's comparison of the two readings.
    pub(crate) overage_included: Option<UsageWindow>,
}

/// Why a fetch did not produce a usable payload. Kept apart from `UsageError`, which surfaces only when the
/// fetch task itself panicked; an ordinary upstream failure always yields a snapshot instead, empty on a
/// first-ever fetch, so the not-before that gates the next attempt is never lost for want of one to attach to.
enum FetchFailure {
    Message(String),
    /// The instant the 429 arrived on both clocks, which the hold runs from, and the `Retry-After` it asked for.
    RateLimited {
        received: Stamp,
        retry_after: Option<i64>,
    },
    Issue(PollIssue),
}

/// Whose reading a fetch or a cache entry is. A deleted id created again draws a new incarnation but starts
/// over at lifecycle generation 1, so the generation alone would take the old holder's answer for the new one's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Identity {
    incarnation: u64,
    lifecycle_generation: u64,
}

impl Identity {
    fn of(account: &AccountRow) -> Identity {
        let (incarnation, lifecycle_generation) = account.sign_in();
        Identity {
            incarnation,
            lifecycle_generation,
        }
    }

    fn of_limit_resets(row: &LimitResetsRow) -> Identity {
        Identity {
            incarnation: row.incarnation,
            lifecycle_generation: row.lifecycle_generation,
        }
    }

    fn at(self, credential_generation: u64) -> Refused {
        Refused {
            incarnation: self.incarnation,
            lifecycle_generation: self.lifecycle_generation,
            credential_generation,
        }
    }
}

/// The snapshot cached for a first-ever fetch that failed: no windows to fall back on, but a real snapshot
/// all the same, so its `not_before` survives in the same cache entry instead of being discarded for lack
/// of a prior one to update.
fn empty_snapshot(
    account_id: &str,
    generation: Option<u64>,
    fetched_at: i64,
    error: String,
) -> UsageSnapshot {
    UsageSnapshot {
        account_id: account_id.to_string(),
        identity_generation: generation.unwrap_or_default(),
        fetched_at,
        windows: Vec::new(),
        fable_window: None,
        extra_usage: None,
        raw_keys: Vec::new(),
        error: Some(error),
        spend: None,
        fable_week_share: None,
    }
}

/// An instant on the service's monotonic clock, in milliseconds from that clock's origin. A type of its own, so the
/// compiler refuses a wall instant at each write and each compare of the hold.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MonotonicInstant(i64);

impl MonotonicInstant {
    fn saturating_add(self, wait: i64) -> MonotonicInstant {
        MonotonicInstant(self.0.saturating_add(wait))
    }
}

/// One moment read on both clocks, so a reading of another moment cannot stand in for either half.
#[derive(Clone, Copy)]
struct Stamp {
    wall: i64,
    monotonic: MonotonicInstant,
}

impl Stamp {
    /// The monotonic `instant` on the wall clock, counted from this moment.
    fn wall_of(self, instant: MonotonicInstant) -> i64 {
        self.wall
            .saturating_add(instant.0.saturating_sub(self.monotonic.0))
    }
}

struct CachedEntry {
    fetched_at: i64,
    identity: Identity,
    /// On the monotonic clock, so a step of the host's clock neither lengthens nor shortens the hold. `None` until a
    /// 429 arms it, to the ladder's step or the capped `Retry-After` past the 429's arrival. Any other answer leaves it
    /// as it stands, so the next read waits for nothing but a 429's hold.
    not_before: Option<MonotonicInstant>,
    snapshot: UsageSnapshot,
    /// The endpoint whose 429 armed the hold, named in the held answer.
    held_by: &'static str,
    backoff_since: Option<i64>,
    last_clean_at: Option<i64>,
    /// The message of the last attempt that was not clean; `None` after a clean one.
    last_error: Option<String>,
    last_outcome: PollOutcome,
    rate_limited_in_a_row: u32,
}

impl CachedEntry {
    /// Counts a 429 against the account: the ladder steps, a run starts unless one is under way, and the hold
    /// becomes the `Retry-After` asked for or else the ladder's step, never shorter than one already armed.
    /// Answers the run's start when this 429 opened it. `at` is the 429's arrival.
    fn rate_limited(
        &mut self,
        account_id: &str,
        endpoint: &'static str,
        at: Stamp,
        retry_after: Option<i64>,
    ) -> Option<BackoffEdge> {
        let opens_run = self.backoff_since.is_none();
        self.rate_limited_in_a_row = self.rate_limited_in_a_row.saturating_add(1);
        self.backoff_since.get_or_insert(at.wall);
        self.last_outcome = PollOutcome::RateLimited;
        self.held_by = endpoint;
        let wait = retry_after.unwrap_or_else(|| ladder_step(self.rate_limited_in_a_row));
        let end = at.monotonic.saturating_add(wait);
        let until = self.not_before.map_or(end, |armed| armed.max(end));
        self.not_before = Some(until);
        // No monotonic instant leaves the service, so the warning and the start event name the hold's end on the wall
        // clock of the 429's arrival.
        let next_attempt_at = at.wall_of(until);
        self.last_error = Some(self.hold_message());
        tracing::warn!(
            account = %account_id,
            next_attempt_at = %phoebis_store::utc_stamp(next_attempt_at),
            retry_after_ms = ?retry_after,
            "the {endpoint} endpoint rate-limited the account"
        );
        opens_run.then(|| BackoffEdge::Started {
            account_id: account_id.to_string(),
            at: at.wall,
            endpoint,
            // A run opens on a 429 alone, so the status is its reason. The hold's sentence is the snapshot's.
            reason: "429".into(),
            attempts: self.rate_limited_in_a_row,
            next_attempt_at,
            last_clean_at: self.last_clean_at,
        })
    }

    /// The cached snapshot marked as no new reading, for a caller asking while the account waits out its hold:
    /// the poll and a manual refresh must not record the cached windows as freshly read.
    fn held_answer(&self) -> UsageSnapshot {
        UsageSnapshot {
            error: Some(self.hold_message()),
            ..self.snapshot.clone()
        }
    }

    /// The one sentence the held answer and the poll's last error both read. It names the endpoint alone: the
    /// deadline is `not_before`, which the status converts to a wall instant and answers as `next_attempt_at` for the
    /// console to print in the viewer's zone.
    fn hold_message(&self) -> String {
        format!("the {} endpoint rate-limited the account", self.held_by)
    }

    fn status(&self, at: Stamp) -> PollStatus {
        PollStatus {
            backoff_since: self.backoff_since,
            last_attempt_at: self.fetched_at,
            last_clean_at: self.last_clean_at,
            last_error: self.last_error.clone(),
            last_outcome: self.last_outcome,
            next_attempt_at: self.held_until(at.monotonic).map(|until| at.wall_of(until)),
            rate_limited_in_a_row: self.rate_limited_in_a_row,
        }
    }

    /// The hold's end while the hold still stands at the monotonic instant `now`.
    fn held_until(&self, now: MonotonicInstant) -> Option<MonotonicInstant> {
        self.not_before.filter(|end| now < *end)
    }
}

/// A transport failure of any of the three reads, under the text the snapshot, the profile refresh and the limit
/// resets read's warning record for one.
fn transport_fault(endpoint: &'static str, error: &str) -> PollFault {
    PollFault {
        endpoint,
        status: None,
        text: format!("transport: {error}"),
    }
}

/// A status any of the three reads is refused with, under the one sentence the snapshot, the profile read and the
/// limit resets read's warning record for it.
fn status_fault(endpoint: &'static str, status: u16) -> PollFault {
    PollFault {
        endpoint,
        status: Some(status),
        text: format!("{endpoint} request rejected with status {status}"),
    }
}

/// A usage status other than 200 and 429: the 401 that sends the account to the re-pair under `fence`, the 403 that
/// names an organization's refusal, and every other status a passing fault.
fn usage_refusal(status: u16, body: &[u8], fence: Refused) -> FetchFailure {
    if status == 401 {
        return FetchFailure::Issue(PollIssue::Unauthorized(fence));
    }
    let fault = status_fault(USAGE_ENDPOINT, status);
    FetchFailure::Issue(match error_code(body) {
        Some(code) if status == 403 && code == PLAN_REFUSED_CODE => {
            PollIssue::PlanRefused { fault, code }
        }
        _ => PollIssue::Fault(fault),
    })
}

/// An error body's `error.details.error_code`, `None` for a body that is no JSON or names none.
fn error_code(body: &[u8]) -> Option<String> {
    let body: Value = serde_json::from_slice(body).ok()?;
    Some(body["error"]["details"]["error_code"].as_str()?.to_string())
}

/// Set by the first block that names the router's pinned client as its ineligible reason, so the warning logs once
/// per process.
static PINNED_CLIENT_WARNED: AtomicBool = AtomicBool::new(false);

/// One warning per process where a block's ineligible reason is the router's own pinned client: every card then
/// loses its resets for a cause the console does not show.
fn warn_pinned_client(account_id: &str, block: Option<&LimitResets>) {
    let Some(reason) = block.and_then(|block| block.ineligible_reason.as_deref()) else {
        return;
    };
    if matches!(reason, "cli_version" | "surface")
        && !PINNED_CLIENT_WARNED.swap(true, Ordering::Relaxed)
    {
        tracing::warn!(
            account = %account_id,
            reason = %reason,
            "the upstream offers no limit reset to the router's pinned client"
        );
    }
}

/// The ladder's wait for the `in_a_row`-th 429 in a row, counted from 1.
fn ladder_step(in_a_row: u32) -> i64 {
    (in_a_row as usize)
        .checked_sub(1)
        .and_then(|index| BACKOFF_LADDER_MS.get(index))
        .copied()
        .unwrap_or(BACKOFF_CAP_MS)
}

type FetchOutcome = Result<(UsageSnapshot, Option<PollIssue>), String>;
type SharedFetch = Joined<Result<(UsageSnapshot, IssueSlot), String>>;

/// A fetch's issue, shared by the fetch's callers so that one of them takes it, beside whether the caller that started
/// the fetch left.
#[derive(Clone, Default)]
struct IssueSlot(Arc<Mutex<SlotState>>);

#[derive(Default)]
struct SlotState {
    issue: Option<PollIssue>,
    starter_left: bool,
}

impl IssueSlot {
    fn state(&self) -> MutexGuard<'_, SlotState> {
        self.0.lock().expect(LOCK_POISONED)
    }

    /// The issue for the starter, or for a joined caller once the starter left, taken so that no other caller reads
    /// it. A joined caller that reads the answer ahead of a starter which is dropped before it resumes takes nothing,
    /// and where no joined caller reads it behind that drop, the issue goes unreported: the next fetch of the account
    /// raises a standing fault again.
    fn claim(&self, started: bool) -> Option<PollIssue> {
        let mut state = self.state();
        if started || state.starter_left {
            state.issue.take()
        } else {
            None
        }
    }
}

/// Held by the starter across its wait for the fetch and dropped with its call however that ends. A starter that read
/// the answer took the issue already, so the drop hands the issue on only where the call was dropped before it read the
/// answer, as a refresh's handler is when its client goes away.
struct StarterGuard(IssueSlot);

impl Drop for StarterGuard {
    fn drop(&mut self) {
        self.0.state().starter_left = true;
    }
}

type SharedResetsRead = Joined<Result<Option<LimitResets>, UsageError>>;

/// Each account's entry beside the holder it was written for, so an entry an earlier holder of the id left never
/// answers for a later one.
#[derive(Default)]
struct HolderMap<T>(HashMap<String, (Identity, T)>);

impl<T> HolderMap<T> {
    fn get(&self, account_id: &str, holder: Identity) -> Option<&T> {
        self.0
            .get(account_id)
            .filter(|entry| entry.0 == holder)
            .map(|entry| &entry.1)
    }

    fn get_mut(&mut self, account_id: &str, holder: Identity) -> Option<&mut T> {
        self.0
            .get_mut(account_id)
            .filter(|entry| entry.0 == holder)
            .map(|entry| &mut entry.1)
    }

    fn insert(&mut self, account_id: &str, holder: Identity, value: T) {
        self.0.insert(account_id.to_string(), (holder, value));
    }

    fn remove(&mut self, account_id: &str) {
        self.0.remove(account_id);
    }
}

impl<T: Default> HolderMap<T> {
    /// The holder's entry, started over where another holder's stands.
    fn slot(&mut self, account_id: &str, holder: Identity) -> &mut T {
        let entry = self
            .0
            .entry(account_id.to_string())
            .or_insert_with(|| (holder, T::default()));
        if entry.0 != holder {
            *entry = (holder, T::default());
        }
        &mut entry.1
    }
}

/// A monotonic clock in milliseconds from an origin of its own, which no step of the host's clock moves. The hold on
/// an account's usage reads is measured on it.
pub type MonotonicClock = Arc<dyn Fn() -> i64 + Send + Sync>;

struct Inner {
    cache: Mutex<HashMap<String, CachedEntry>>,
    inflight: Mutex<HashMap<String, SharedFetch>>,
    resets_inflight: Mutex<HashMap<String, SharedResetsRead>>,
    /// The reauth mark an account's last failed acquisition landed, until a caller takes it: a call answers a
    /// snapshot, a profile, a block or a claim, none of which carries the mark, and the routing hears of it only from
    /// a report.
    landed_marks: Mutex<HashMap<String, LandedMark>>,
    /// The limit resets read each account's poll slot decides by, beside the holder it was written for.
    resets_memory: Mutex<HolderMap<LimitResetsMemory>>,
    /// The accounts whose reload of the router behind a profile read failed, until a reload lands. The scheduler's
    /// reads and the admin's share the service, so they share the debt. A removed account's id stays, since no read
    /// asks for it.
    owed_reloads: Mutex<HashSet<String>>,
    /// One lock over the kept request ids and the claims on their way, so `invalidate` and a claim's settling never
    /// interleave.
    claim_memory: Mutex<ClaimMemory>,
    on_backoff: Mutex<Option<BackoffHook>>,
    semaphore: Semaphore,
    manager: Arc<CredentialManager>,
    control: Arc<ControlClient>,
    profile: &'static Profile,
    store: Arc<Store>,
    clock: Clock,
    monotonic: MonotonicClock,
}

/// The account's task already in `map`, joined, or else `task` spawned and recorded there, with whether this call
/// spawned it.
fn join_or_spawn<T, F>(
    inner: &Arc<Inner>,
    map: InflightMap<Inner, Joined<T>>,
    account_id: &str,
    panicked: fn() -> T,
    task: impl FnOnce(Arc<Inner>, String) -> F,
) -> (Joined<T>, bool)
where
    T: Clone + Send + Sync + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let mut inflight = map(inner).lock().expect(LOCK_POISONED);
    if let Some(existing) = inflight.get(account_id) {
        return (existing.clone(), false);
    }
    let shared = spawn_into(&mut inflight, inner, map, account_id, panicked, task);
    (shared, true)
}

pub struct UsageService {
    inner: Arc<Inner>,
}

/// What the poll's slot decides a limit resets read by, as the service remembers it for the row's holder. A restart
/// forgets it, and `invalidate` drops it. An entry is keyed by its holder, so one written for an earlier holder
/// never answers for a later one.
#[derive(Clone, Debug, Default)]
pub struct LimitResetsMemory {
    /// The windows that read at their limit in the cached snapshot when the last read was sent, empty where the
    /// service remembers none.
    pub at_limit: BTreeSet<String>,
    /// Whether a read is due whatever the hour says, until the next read starts its first try.
    pub due: bool,
    /// The instant the last read that sent a request took ahead of its first try, clean or failed.
    pub last_sent_at: Option<i64>,
}

/// The router's class of a claim that left.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClaimOutcome {
    Refused,
    Unsettled,
    Used,
}

impl ClaimOutcome {
    /// `refused`, `unsettled` or `used`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Refused => "refused",
            Self::Unsettled => "unsettled",
            Self::Used => "used",
        }
    }
}

/// One claim that left, as the service answers it.
#[derive(Clone, Debug)]
pub struct Claim {
    /// The instant the answer arrived or the request failed, on the service's clock.
    pub at: i64,
    /// The grant's label in the stored block the claim was checked on.
    pub label: String,
    pub outcome: ClaimOutcome,
    pub reply: ClaimReply,
    /// The request id the claim sent.
    pub request_id: String,
}

/// What came back for a claim that left: a head, or the transport error of a request that got none.
#[derive(Clone, Debug)]
pub enum ClaimReply {
    Answered {
        /// The answer where the upstream sent one that parsed and names a `result`.
        answer: Option<ClaimAnswer>,
        status: u16,
    },
    /// The transport error's text.
    Failed(String),
}

impl Claim {
    /// The answer where the upstream sent one that parsed and names a `result`.
    pub fn answer(&self) -> Option<&ClaimAnswer> {
        match &self.reply {
            ClaimReply::Answered { answer, .. } => answer.as_ref(),
            ClaimReply::Failed(_) => None,
        }
    }

    /// The transport error's text, `None` where a head arrived.
    pub fn error(&self) -> Option<&str> {
        match &self.reply {
            ClaimReply::Answered { .. } => None,
            ClaimReply::Failed(error) => Some(error),
        }
    }

    /// The HTTP status, `None` where no head arrived.
    pub fn status(&self) -> Option<u16> {
        match &self.reply {
            ClaimReply::Answered { status, .. } => Some(*status),
            ClaimReply::Failed(_) => None,
        }
    }
}

/// Why a claim sent nothing.
#[derive(Debug)]
pub enum ClaimRefusal {
    /// The account's row reads another holder than the one the caller confirmed, or the row and its block no longer
    /// answer the token the caller named.
    AccountChanged,
    /// A claim of the account is on its way.
    InFlight,
    /// The stored identity names no organization id of the form a request's path may carry.
    NoOrganization,
    /// The token could not be acquired, or the request cannot have reached the upstream, with the sentence.
    NotSent(String),
    /// The stored block does not read the grant usable at the service's clock: another state, a grant the block does
    /// not list, or no stored block.
    NotUsable,
}

/// A version 4 UUID in its lowercase form, as the client's `randomUUID` makes a claim's request id.
fn new_request_id() -> String {
    let mut bytes = [0u8; 16];
    random::fill(&mut bytes);
    random::uuid_v4_of(u128::from_be_bytes(bytes))
}

/// One holder's kept request ids by grant id, each with the instant its unsettled outcome arrived and the grant's
/// count its attempt read.
type KeptIds = HashMap<String, (String, i64, u32)>;

#[derive(Default)]
struct ClaimMemory {
    /// The kept request ids by account id and grant id, with the holder they were kept under, the instant the
    /// unsettled outcome arrived and the grant's count the first attempt read.
    kept: HolderMap<KeptIds>,
    /// The accounts with a claim on its way, each with whether an `invalidate` crossed it: a claim crossed before its
    /// token is acquired sends nothing, and one crossed after that keeps no id.
    on_their_way: HashMap<String, bool>,
}

impl ClaimMemory {
    /// Whether an `invalidate` crossed the account's claim on its way.
    fn crossed(&self, account_id: &str) -> bool {
        self.on_their_way.get(account_id) == Some(&true)
    }
}

/// Ends an account's claim on its way when the claim ends, however it ends.
struct ClaimGuard<'a> {
    account_id: String,
    inner: &'a Inner,
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut claims) = self.inner.claim_memory.lock() {
            claims.on_their_way.remove(&self.account_id);
        }
    }
}

/// The outcome and the answer of a claim whose head arrived, classed as the client classes it: a 401, 403 or 429
/// refuses with no answer, any other status but 200 leaves the claim unsettled, and a parsed answer takes its class
/// from its word. A 200 whose body does not parse answers the parse's refusal.
fn answered(
    status: u16,
    body: &[u8],
    repeated: bool,
) -> Result<(ClaimOutcome, Option<ClaimAnswer>), OauthError> {
    match status {
        401 | 403 | 429 => Ok((ClaimOutcome::Refused, None)),
        200 => {
            let answer = parse_claim_answer(body)?;
            Ok((class_of(&answer.result, repeated), Some(answer)))
        }
        _ => Ok((ClaimOutcome::Unsettled, None)),
    }
}

/// The class of a parsed answer's `result`. A word the router does not know leaves the claim unsettled, since it
/// says nothing about whether the reset was spent.
fn class_of(result: &str, repeated: bool) -> ClaimOutcome {
    match result {
        "reset" => ClaimOutcome::Used,
        "already_used" | "ineligible" | "not_limited" => ClaimOutcome::Refused,
        // A cooldown that answers a repeat can be the first attempt's own, which may have spent the reset.
        "cooldown" if !repeated => ClaimOutcome::Refused,
        _ => ClaimOutcome::Unsettled,
    }
}

impl UsageService {
    pub fn new(
        manager: Arc<CredentialManager>,
        control: Arc<ControlClient>,
        profile: &'static Profile,
        concurrency: usize,
        clock: Clock,
        monotonic: MonotonicClock,
    ) -> Self {
        let store = manager.store().clone();
        UsageService {
            inner: Arc::new(Inner {
                cache: Mutex::new(HashMap::new()),
                inflight: Mutex::new(HashMap::new()),
                resets_inflight: Mutex::new(HashMap::new()),
                landed_marks: Mutex::new(HashMap::new()),
                resets_memory: Mutex::new(HolderMap::default()),
                owed_reloads: Mutex::new(HashSet::new()),
                claim_memory: Mutex::new(ClaimMemory::default()),
                on_backoff: Mutex::new(None),
                semaphore: Semaphore::new(concurrency),
                manager,
                control,
                profile,
                store,
                clock,
                monotonic,
            }),
        }
    }

    /// The scheduled poll's and the admin refresh's read: the endpoint under the account's hold, joined to a fetch
    /// already out and written to the cache `latest` reads, so a poll beside a manual refresh makes one request and
    /// a held-down refresh button cannot turn into a stream of requests against an endpoint that rate-limits per
    /// account. A held account answers its last snapshot with the error set. The typed issue of the fetch goes to the
    /// caller that started it, or, where that caller left during the fetch, to the first joined caller that reads the
    /// answer, so one issue is reported once. The issue is `None` on a clean read, a held answer and a joined caller
    /// whose starter still runs.
    pub async fn poll_reporting(
        &self,
        account_id: &str,
    ) -> Result<(UsageSnapshot, Option<PollIssue>), UsageError> {
        let now = self.inner.monotonic_now();
        if let Some(held) = self.inner.held(account_id, now) {
            return Ok((held, None));
        }
        self.join_or_start(account_id).await
    }

    /// The re-pair mark for a usage 401 under `StateCause::AuthFailed`, through the manager's conditional write.
    pub fn mark_auth_failed(&self, account_id: &str, refused: Refused) -> Option<LandedMark> {
        self.inner.manager.mark_auth_failed(account_id, refused)
    }

    /// The service's clock, which stamps its attempts, for a caller that records what an attempt found.
    pub fn now(&self) -> i64 {
        (self.inner.clock)()
    }

    /// Records that the account's profile reports no plan, so the poll sends it no usage request: the standing's last
    /// error names the pause, and the snapshot keeps the windows it last read. A backoff run open at the pause ends
    /// with it, its `Ended` edge handed to the hook as a clean answer's is.
    pub fn plan_ended(&self, account_id: &str) {
        let at = (self.inner.clock)();
        let edge = {
            let (mut cache, holder) = self.inner.cache_for_first_entry(account_id);
            match cache.get_mut(account_id) {
                Some(entry) => {
                    entry.last_error = Some(PLAN_ENDED.into());
                    // The paused poll sends no usage request, so the clean answer that ends a run never comes: a
                    // run left open would hold `poll_backoff` and keep the ledger's end row unwritten until a restart.
                    let edge = entry.backoff_since.take().map(|since| BackoffEdge::Ended {
                        account_id: account_id.to_string(),
                        at,
                        since,
                        attempts: std::mem::take(&mut entry.rate_limited_in_a_row),
                        resumed_at: at,
                        cause: BackoffEndCause::PlanEnded,
                    });
                    self.inner.backoff_hook(edge)
                }
                None => {
                    // A start reads the profile before any usage request, so the pause has no entry to name it on yet.
                    cache.insert(
                        account_id.to_string(),
                        Inner::first_entry(account_id, holder, at, PLAN_ENDED),
                    );
                    None
                }
            }
        };
        announce(edge);
    }

    /// Ends the pause `plan_ended` recorded, for a profile that reports a plan again, by clearing its sentence alone.
    /// The ladder stands: a backoff run still open closes at the next clean usage poll, whose end counts the run's
    /// 429s and resets the ladder as every clean poll does, and a 429 before it continues the run's ladder.
    pub fn plan_restored(&self, account_id: &str) {
        let mut cache = self.inner.cache.lock().expect(LOCK_POISONED);
        let Some(entry) = cache.get_mut(account_id) else {
            return;
        };
        if entry.last_error.as_deref() == Some(PLAN_ENDED) {
            entry.last_error = None;
        }
    }

    /// Notes that a reload of the router behind the account's profile read failed, so the account owes one.
    pub fn note_failed_reload(&self, account_id: &str) {
        self.inner
            .owed_reloads
            .lock()
            .expect(LOCK_POISONED)
            .insert(account_id.to_string());
    }

    /// Clears the reload the account owes, for a reload of the router that landed.
    pub fn clear_failed_reload(&self, account_id: &str) {
        self.inner
            .owed_reloads
            .lock()
            .expect(LOCK_POISONED)
            .remove(account_id);
    }

    /// Whether the account owes a reload of the router that failed behind one of its profile reads.
    pub fn owes_reload(&self, account_id: &str) -> bool {
        self.inner
            .owed_reloads
            .lock()
            .expect(LOCK_POISONED)
            .contains(account_id)
    }

    /// How much longer the account waits out its backoff, measured on the service's monotonic clock. `None` when it may
    /// be asked now.
    pub fn held_for(&self, account_id: &str) -> Option<Duration> {
        let now = self.inner.monotonic_now();
        let not_before = self.inner.next_attempt_at(account_id, now)?;
        Some(Duration::from_millis((not_before.0 - now.0) as u64))
    }

    /// The last snapshot held for the account's row, clean or carrying its last attempt's error, with no fetch.
    /// `None` for an entry another holder of the id left behind (a re-pairing or a delete and a new account
    /// under the id that no route invalidated), so no caller shows the old holder's windows as the new one's. The
    /// holder is the row the caller holds, so the answer is for the account its response shows.
    pub fn latest_for(&self, account: &AccountRow) -> Option<UsageSnapshot> {
        let identity = Identity::of(account);
        self.inner
            .cache
            .lock()
            .expect(LOCK_POISONED)
            .get(&account.id)
            .filter(|entry| entry.identity == identity)
            .map(|entry| entry.snapshot.clone())
    }

    /// The account's standing after its last attempt; `None` for an account not asked since the process
    /// started or since `invalidate` cleared it.
    pub fn poll_status(&self, account_id: &str) -> Option<PollStatus> {
        let now = self.inner.stamp();
        let cache = self.inner.cache.lock().expect(LOCK_POISONED);
        cache.get(account_id).map(|entry| entry.status(now))
    }

    /// `poll_status` of the account's id and the standing's reads of the snapshot `latest_for` answers for its row,
    /// under one take of the cache and with no copy of the snapshot, for a caller that lists every account's standing.
    pub fn standing_for(
        &self,
        account: &AccountRow,
    ) -> (Option<PollStatus>, Option<LatestStanding>) {
        let now = self.inner.stamp();
        let identity = Identity::of(account);
        let cache = self.inner.cache.lock().expect(LOCK_POISONED);
        let Some(entry) = cache.get(&account.id) else {
            return (None, None);
        };
        let latest = (entry.identity == identity).then(|| LatestStanding {
            error: entry.snapshot.error.clone(),
            fetched_at: entry.snapshot.fetched_at,
            has_windows: entry.snapshot.has_windows(),
        });
        (Some(entry.status(now)), latest)
    }

    /// The Fable week's share in the snapshot `latest_for` answers for the row, with no copy of the snapshot.
    pub fn fable_week_share_for(&self, account: &AccountRow) -> Option<f64> {
        let identity = Identity::of(account);
        self.inner
            .cache
            .lock()
            .expect(LOCK_POISONED)
            .get(&account.id)
            .filter(|entry| entry.identity == identity)
            .and_then(|entry| entry.snapshot.fable_week_share)
    }

    /// The windows at their limit in the snapshot `latest_for` answers for the row, with no copy of the snapshot.
    pub fn windows_at_limit_for(&self, account: &AccountRow) -> Option<BTreeSet<String>> {
        self.inner
            .windows_at_limit_of(&account.id, Identity::of(account))
    }

    /// The reauth mark the account's last failed acquisition landed, once: the quota poll's reads and the admin's
    /// reads and claims take it after their call to report it to the routing.
    pub fn take_landed_mark(&self, account_id: &str) -> Option<LandedMark> {
        self.inner
            .landed_marks
            .lock()
            .expect(LOCK_POISONED)
            .remove(account_id)
    }

    /// Replaces the hook every backoff edge is handed to. No edge reaches a hook before one is set.
    pub fn set_on_backoff(&self, hook: BackoffHook) {
        *self.inner.on_backoff.lock().expect(LOCK_POISONED) = Some(hook);
    }

    /// Drops what the service holds for the account: the cached snapshot, the remembered limit resets read with its
    /// limit set and its due mark, and the kept request ids. A pairing keeps the holder those are keyed by, so the
    /// remembered hour would hold back the read that fills the block the pairing cleared, and a kept id would go out
    /// for the next pairing. A claim on its way across the call keeps no id, and where the call crosses its token's
    /// acquisition, it sends none.
    pub fn invalidate(&self, account_id: &str) {
        self.inner
            .cache
            .lock()
            .expect(LOCK_POISONED)
            .remove(account_id);
        self.inner
            .resets_memory
            .lock()
            .expect(LOCK_POISONED)
            .remove(account_id);
        let mut claims = self.inner.claim_memory.lock().expect(LOCK_POISONED);
        claims.kept.remove(account_id);
        // A claim on its way was reserved under the pairing before this call, so it keeps no id for the next one, and
        // where the call crosses its token's acquisition, it sends none.
        if let Some(crossed) = claims.on_their_way.get_mut(account_id) {
            *crossed = true;
        }
    }

    async fn join_or_start(
        &self,
        account_id: &str,
    ) -> Result<(UsageSnapshot, Option<PollIssue>), UsageError> {
        let slot = IssueSlot::default();
        let (shared, started) = join_or_spawn(
            &self.inner,
            |inner| &inner.inflight,
            account_id,
            || Err("usage fetch panicked".to_string()),
            |inner, id| {
                let slot = slot.clone();
                async move {
                    inner.fetch_and_cache(&id).await.map(|(snapshot, issue)| {
                        slot.state().issue = issue;
                        (snapshot, slot)
                    })
                }
            },
        );
        let _starter = started.then(|| StarterGuard(slot));
        let (snapshot, slot) = shared.await.map_err(UsageError::Unavailable)?;
        Ok((snapshot, slot.claim(started)))
    }

    /// The profile document, fetched now: the usage cache's `not_before` gates it and a 429 here counts against
    /// that gate, so the two endpoints share one backoff per account.
    pub async fn profile(&self, account_id: &str) -> Result<ProfileResponse, UsageError> {
        self.inner.refuse_while_held(account_id)?;
        let (_, body) = self
            .inner
            .read_control(
                account_id,
                ControlKind::Profile,
                PROFILE_ENDPOINT,
                PROFILE_ENDPOINT,
                || (),
            )
            .await?;
        parse_profile(&body).map_err(|error| UsageError::Unavailable(format!("parse: {error}")))
    }

    /// The account's limit resets, read now in the client's shape and stored on its row: the block as stored, `None`
    /// where the body carried none. An answer that lands after a claim's fold or a pairing writes nothing, the read
    /// stays due for the account's next poll slot, and the caller reads what the row holds. Refused while the account
    /// waits out its hold, and a 429 counts on that hold.
    pub async fn limit_resets(&self, account_id: &str) -> Result<Option<LimitResets>, UsageError> {
        self.inner.refuse_while_held(account_id)?;
        let (shared, _) = join_or_spawn(
            &self.inner,
            |inner| &inner.resets_inflight,
            account_id,
            || Err(UsageError::Unavailable("limit resets read panicked".into())),
            |inner, id| async move {
                let outcome = inner.read_limit_resets(&id).await;
                // Logged here, once per read, however many callers joined it.
                if let Err(UsageError::Fault(fault)) = &outcome {
                    tracing::warn!(
                        account = %id,
                        status = %fault.status_text(),
                        error = %fault.text,
                        "a read of the limit resets failed"
                    );
                }
                outcome
            },
        );
        shared.await
    }

    /// The limit resets read the service remembers for the row's holder, the default where it remembers none.
    pub fn limit_resets_memory(&self, account: &AccountRow) -> LimitResetsMemory {
        self.inner
            .resets_memory
            .lock()
            .expect(LOCK_POISONED)
            .get(&account.id, Identity::of(account))
            .cloned()
            .unwrap_or_default()
    }

    /// Marks the account's limit resets read due for its next poll slot.
    pub fn mark_limit_resets_due(&self, account: &AccountRow) {
        self.inner
            .mark_resets_due(&account.id, Identity::of(account));
    }

    /// Claims `grant_id` for the holder of `account`, the row the caller read and confirmed the reset on. A grant id
    /// repeats across accounts, so the claim never follows the id to another holder. `expected_revision`, where the
    /// caller names one, is the `limit_resets_token` of the block the reset was confirmed on, and a claim whose row
    /// and block no longer answer it sends nothing.
    pub async fn claim_limit_reset(
        &self,
        account: &AccountRow,
        grant_id: &str,
        expected_revision: Option<u64>,
    ) -> Result<Claim, ClaimRefusal> {
        let inner = &self.inner;
        let account_id = account.id.as_str();
        // The caller confirmed this holder's reset. A grant id names a promotion and repeats across accounts, so
        // an account created again under the id must not have its own spent.
        let holder = Identity::of(account);
        let row = inner
            .store
            .account(account_id)
            .ok()
            .flatten()
            .filter(|row| Identity::of(row) == holder)
            .ok_or(ClaimRefusal::AccountChanged)?;
        let organization = row
            .organization()
            // The id becomes a part of the request's path, so nothing but a UUID's characters reaches the target.
            .filter(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
            .ok_or(ClaimRefusal::NoOrganization)?;
        // Two requests at once could spend two resets on one intent.
        let _on_its_way = inner
            .begin_claim(account_id)
            .ok_or(ClaimRefusal::InFlight)?;
        // Checked under the reservation, so a second click finds the count the first one's fold left, and matched
        // whole against the stored block, so an id that reaches the upstream is one the upstream sent. The epoch
        // comes from the same read: a pairing that lands before the answer moves it, and the fold writes nothing.
        let (label, epoch, read_left) = inner
            .usable_grant(account_id, grant_id)
            .ok_or(ClaimRefusal::NotUsable)?;
        // The confirmation can be older than the caller's row: a dialog stays open across a delete and a create under
        // the id, a pairing, and a use from another window, each of which this token tells apart.
        if expected_revision
            .is_some_and(|sent| sent != limit_resets_token(holder.incarnation, epoch))
        {
            return Err(ClaimRefusal::AccountChanged);
        }
        let token = inner
            .acquire_token(account_id)
            .await
            .map_err(ClaimRefusal::NotSent)?;
        // The acquisition can wait on a refresh, long enough for the id to pass to another holder or for a pairing to
        // land, and a pairing keeps the holder, so the reservation's flag tells of it.
        if inner.identity(account_id) != Some(holder)
            || inner
                .claim_memory
                .lock()
                .expect(LOCK_POISONED)
                .crossed(account_id)
        {
            return Err(ClaimRefusal::AccountChanged);
        }
        let (request_id, kept_left) = inner.request_id_for(account_id, holder, grant_id);
        let repeated = kept_left.is_some();
        // A repeat's answer is for the first attempt's use, so the fold counts from what that attempt read.
        let counted = kept_left.unwrap_or(read_left);
        let request = claim_request(
            inner.profile,
            organization,
            token.secret.expose(),
            grant_id,
            &request_id,
        );
        let sent = inner
            .control
            .send(request, inner.profile.control.usage.host, CLAIM_TIMEOUT)
            .await;
        let at = (inner.clock)();
        let (outcome, reply) = match sent {
            Err(TransportError::Unreachable(detail)) => return Err(ClaimRefusal::NotSent(detail)),
            Err(error) => (
                ClaimOutcome::Unsettled,
                ClaimReply::Failed(error.to_string()),
            ),
            Ok((head, body)) => {
                let (outcome, answer) =
                    answered(head.status, &body, repeated).unwrap_or_else(|error| {
                        // The claim reads as unsettled with no answer, so this line is the one trace of why.
                        tracing::warn!(
                            account = %account_id,
                            status = %head.status,
                            error = %error,
                            "the answer to a limit reset claim could not be read"
                        );
                        (ClaimOutcome::Unsettled, None)
                    });
                let reply = ClaimReply::Answered {
                    answer,
                    status: head.status,
                };
                (outcome, reply)
            }
        };
        let claim = Claim {
            at,
            label,
            outcome,
            reply,
            request_id,
        };
        inner.settle_request_id(account_id, holder, grant_id, &claim, repeated, counted);
        if let Some(answer) = claim.answer() {
            inner.fold_claim(account_id, holder, epoch, grant_id, counted, answer);
        }
        // An account deleted and created again while the request was out has another holder, whose memory the mark
        // would replace with an empty one.
        if claim.outcome == ClaimOutcome::Refused && inner.identity(account_id) == Some(holder) {
            inner.mark_resets_due(account_id, holder);
        }
        Ok(claim)
    }
}

impl Inner {
    async fn read_limit_resets(&self, account_id: &str) -> Result<Option<LimitResets>, UsageError> {
        // Taken together before anything is sent, and before the token, so a token acquired before a pairing never
        // writes its answer under the pairing's epoch: the store refuses the write of an answer that lands for
        // another holder, or after a claim's fold or a pairing moved the epoch.
        let (holder, epoch) = match self.store.limit_resets_row_of(account_id) {
            Ok(Some(row)) => (Identity::of_limit_resets(&row), row.epoch),
            Ok(None) => return Err(UsageError::Unavailable("account not found".into())),
            Err(error) => return Err(UsageError::Unavailable(format!("store: {error}"))),
        };
        let (sent_at, body) = self
            .read_control(
                account_id,
                ControlKind::LimitResets,
                LIMIT_RESETS_ENDPOINT,
                // The two reads share the endpoint's limit, so the hold is the usage read's own.
                USAGE_ENDPOINT,
                || {
                    let sent_at = (self.clock)();
                    // The due mark ends here, ahead of the read's first try. No line below ends it, so a mark set while
                    // this read is out stands for the next slot.
                    self.remember_resets_read(account_id, holder, sent_at);
                    sent_at
                },
            )
            .await?;
        let block = parse_limit_resets(&body).map_err(|error| {
            UsageError::Fault(PollFault {
                endpoint: LIMIT_RESETS_ENDPOINT,
                status: Some(200),
                text: format!("parse: {error}"),
            })
        })?;
        warn_pinned_client(account_id, block.as_ref());
        let text = block.as_ref().map(LimitResets::to_stored);
        let (incarnation, lifecycle) = (holder.incarnation, holder.lifecycle_generation);
        match self.store.set_limit_resets(
            account_id,
            incarnation,
            lifecycle,
            epoch,
            text.as_deref(),
            sent_at,
        ) {
            Ok(true) => {
                self.drop_settled_request_ids(account_id, holder, block.as_ref(), sent_at);
                Ok(block)
            }
            // A fold, a pairing or another holder came between the start and the answer. The read landed nothing,
            // and the instant remembered ahead of its first try would hold the next read back for an hour, so the read
            // stays due under the holder the row has now. The row holds what the caller should read.
            Ok(false) => {
                let Some((row, block)) = self.stored_limit_resets(account_id) else {
                    return Ok(None);
                };
                self.mark_resets_due(account_id, Identity::of_limit_resets(&row));
                Ok(block)
            }
            Err(error) => Err(UsageError::Unavailable(format!("store: {error}"))),
        }
    }

    /// The account's row and the block it stores, `None` for a row that is gone. The block reads `None` without one and
    /// for a text that does not parse.
    fn stored_limit_resets(
        &self,
        account_id: &str,
    ) -> Option<(LimitResetsRow, Option<LimitResets>)> {
        let row = self.store.limit_resets_row_of(account_id).ok().flatten()?;
        let block = row.text.as_deref().and_then(LimitResets::from_stored);
        Some((row, block))
    }

    /// The windows the holder's cached snapshot reads at their limit, `None` where the cache holds none for it.
    fn windows_at_limit_of(&self, account_id: &str, holder: Identity) -> Option<BTreeSet<String>> {
        self.cache
            .lock()
            .expect(LOCK_POISONED)
            .get(account_id)
            .filter(|entry| entry.identity == holder)
            .map(|entry| entry.snapshot.windows_at_limit())
    }

    /// Writes the holder's entry of the memory ahead of a read's first try: its instant, the windows the cached
    /// snapshot of the same holder reads at their limit, and the due mark's end.
    fn remember_resets_read(&self, account_id: &str, holder: Identity, sent_at: i64) {
        let at_limit = self
            .windows_at_limit_of(account_id, holder)
            .unwrap_or_default();
        self.resets_memory.lock().expect(LOCK_POISONED).insert(
            account_id,
            holder,
            LimitResetsMemory {
                at_limit,
                due: false,
                last_sent_at: Some(sent_at),
            },
        );
    }

    /// Sets the due mark in the holder's entry of the memory.
    fn mark_resets_due(&self, account_id: &str, holder: Identity) {
        self.resets_memory
            .lock()
            .expect(LOCK_POISONED)
            .slot(account_id, holder)
            .due = true;
    }

    /// Reserves the account for one claim, `None` while another is on its way.
    fn begin_claim(&self, account_id: &str) -> Option<ClaimGuard<'_>> {
        let mut claims = self.claim_memory.lock().expect(LOCK_POISONED);
        if claims.on_their_way.contains_key(account_id) {
            return None;
        }
        claims.on_their_way.insert(account_id.to_string(), false);
        Some(ClaimGuard {
            account_id: account_id.to_string(),
            inner: self,
        })
    }

    /// The grant's label, the stored block's epoch and the grant's count where the block reads the grant usable at
    /// the service's clock, `None` for another state, for a grant the block does not list and for a row with no block.
    fn usable_grant(&self, account_id: &str, grant_id: &str) -> Option<(String, u64, u32)> {
        let (row, block) = self.stored_limit_resets(account_id)?;
        let block = block?;
        let at = block.grants.iter().position(|grant| grant.id == grant_id)?;
        let usable = grant_states(&block, (self.clock)())[at].state == GrantStatus::Usable;
        usable.then(|| {
            let grant = &block.grants[at];
            (grant.label.clone(), row.epoch, grant.resets_left)
        })
    }

    /// The holder's kept request id for the grant with the count its first attempt read while the id is younger than
    /// `REQUEST_ID_REUSE`, else a new id and `None`.
    fn request_id_for(
        &self,
        account_id: &str,
        holder: Identity,
        grant_id: &str,
    ) -> (String, Option<u32>) {
        let now = (self.clock)();
        let reuse = REQUEST_ID_REUSE.as_millis() as i64;
        let claims = self.claim_memory.lock().expect(LOCK_POISONED);
        let kept = claims
            .kept
            .get(account_id, holder)
            .and_then(|ids| ids.get(grant_id))
            .filter(|(_, kept_at, _)| now - kept_at < reuse);
        match kept {
            Some((id, _, left)) => (id.clone(), Some(*left)),
            None => (new_request_id(), None),
        }
    }

    /// Keeps the id of an unsettled claim that sent a new one with the count `left` its attempt read, leaves a kept id
    /// as it is after an unsettled repeat, and drops it once the claim settles.
    fn settle_request_id(
        &self,
        account_id: &str,
        holder: Identity,
        grant_id: &str,
        claim: &Claim,
        repeated: bool,
        left: u32,
    ) {
        let mut claims = self.claim_memory.lock().expect(LOCK_POISONED);
        // An `invalidate` crossed the claim, so its id went out under the pairing before and is kept for no other.
        if claims.crossed(account_id) {
            return;
        }
        match claim.outcome {
            ClaimOutcome::Unsettled if repeated => {}
            ClaimOutcome::Unsettled => {
                claims.kept.slot(account_id, holder).insert(
                    grant_id.to_string(),
                    (claim.request_id.clone(), claim.at, left),
                );
            }
            ClaimOutcome::Refused | ClaimOutcome::Used => {
                if let Some(ids) = claims.kept.get_mut(account_id, holder) {
                    ids.remove(grant_id);
                }
            }
        }
    }

    /// Drops the holder's kept request ids that this block read settles: a grant the block no longer lists, or one it
    /// does not read usable while no cooldown lies ahead. An id kept at or after `sent_at`, the instant the read took
    /// ahead of its first try, stays, since that read says nothing about the attempt.
    fn drop_settled_request_ids(
        &self,
        account_id: &str,
        holder: Identity,
        block: Option<&LimitResets>,
        sent_at: i64,
    ) {
        let mut claims = self.claim_memory.lock().expect(LOCK_POISONED);
        let Some(ids) = claims.kept.get_mut(account_id, holder) else {
            return;
        };
        let cooling = block
            .and_then(|block| block.cooldown_until)
            .is_some_and(|until| until > sent_at);
        let states = block
            .map(|block| grant_states(block, sent_at))
            .unwrap_or_default();
        ids.retain(|grant_id, (_, kept_at, _)| {
            // A read sent at the instant the id was kept is not known to follow the attempt.
            if *kept_at >= sent_at {
                return true;
            }
            let listed =
                block.and_then(|block| block.grants.iter().position(|grant| &grant.id == grant_id));
            listed.is_some_and(|at| cooling || states[at].state == GrantStatus::Usable)
        });
    }

    /// Folds a claim's answer into the stored block under the holder and the epoch the claim was checked on, counting
    /// from `counted`, the grant's count the use the answer stands for was checked on.
    fn fold_claim(
        &self,
        account_id: &str,
        holder: Identity,
        epoch: u64,
        grant_id: &str,
        counted: u32,
        answer: &ClaimAnswer,
    ) {
        let folded = self.store.fold_limit_resets(
            account_id,
            holder.incarnation,
            holder.lifecycle_generation,
            epoch,
            |stored| {
                let mut block = LimitResets::from_stored(stored)?;
                fold_claim_answer(&mut block, grant_id, counted, answer);
                Some(block.to_stored())
            },
        );
        // The claim left, so its outcome stands whatever the store does with its answer.
        match folded {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                account = %account_id,
                grant = %grant_id,
                "the stored block took no fold of a limit reset claim's answer"
            ),
            Err(error) => tracing::warn!(
                account = %account_id,
                grant = %grant_id,
                error = %error,
                "the stored block took no fold of a limit reset claim's answer"
            ),
        }
    }

    fn identity(&self, account_id: &str) -> Option<Identity> {
        self.store
            .account(account_id)
            .ok()
            .flatten()
            .map(|account| Identity::of(&account))
    }

    fn monotonic_now(&self) -> MonotonicInstant {
        MonotonicInstant((self.monotonic)())
    }

    fn stamp(&self) -> Stamp {
        let wall = (self.clock)();
        Stamp {
            wall,
            monotonic: self.monotonic_now(),
        }
    }

    /// The cache, locked, with the holder that the account's first entry takes where the cache holds no entry for it.
    /// The holder is read from the store with the lock free, so no reader of the cache waits behind the registry, and
    /// only where the first take of the lock finds no entry: an entry found there stays under the guard handed back,
    /// and the holder reads `None`. A pairing whose invalidation falls between the two takes can leave a first entry
    /// under the earlier holder, and the new sign-in waits out any hold that the entry carries. The polls read the true
    /// state once a clean poll follows the hold, and not at the hold's end: a failed poll keeps the entry's holder.
    fn cache_for_first_entry(
        &self,
        account_id: &str,
    ) -> (
        MutexGuard<'_, HashMap<String, CachedEntry>>,
        Option<Identity>,
    ) {
        let cache = self.cache.lock().expect(LOCK_POISONED);
        if cache.contains_key(account_id) {
            return (cache, None);
        }
        drop(cache);
        let holder = self.identity(account_id);
        (self.cache.lock().expect(LOCK_POISONED), holder)
    }

    /// The cache entry of an account that has none yet, under the holder that the caller read from the store ahead of
    /// the cache's lock, for an attempt at `at` that failed with `error`.
    fn first_entry(
        account_id: &str,
        holder: Option<Identity>,
        at: i64,
        error: &str,
    ) -> CachedEntry {
        let identity = holder.unwrap_or_default();
        CachedEntry {
            fetched_at: at,
            identity,
            not_before: None,
            snapshot: empty_snapshot(
                account_id,
                Some(identity.lifecycle_generation),
                at,
                error.into(),
            ),
            held_by: USAGE_ENDPOINT,
            backoff_since: None,
            last_clean_at: None,
            last_error: Some(error.into()),
            last_outcome: PollOutcome::Failed,
            rate_limited_in_a_row: 0,
        }
    }

    /// The held answer while the account waits out its hold at the monotonic instant `now`.
    fn held(&self, account_id: &str, now: MonotonicInstant) -> Option<UsageSnapshot> {
        let cache = self.cache.lock().expect(LOCK_POISONED);
        let entry = cache.get(account_id)?;
        entry.held_until(now).map(|_| entry.held_answer())
    }

    fn keep_landed_mark(&self, account_id: &str, error: &AcquireError) {
        if let Some(mark) = error.landed_mark() {
            self.landed_marks
                .lock()
                .expect(LOCK_POISONED)
                .insert(account_id.to_string(), mark.clone());
        }
    }

    fn next_attempt_at(&self, account_id: &str, now: MonotonicInstant) -> Option<MonotonicInstant> {
        let cache = self.cache.lock().expect(LOCK_POISONED);
        cache.get(account_id)?.held_until(now)
    }

    fn refuse_while_held(&self, account_id: &str) -> Result<(), UsageError> {
        match self.next_attempt_at(account_id, self.monotonic_now()) {
            Some(_) => Err(UsageError::Unavailable(
                "the account is waiting out a rate limit".into(),
            )),
            None => Ok(()),
        }
    }

    /// The account's token, keeping the mark a failed acquisition landed for the caller's report.
    async fn acquire_token(&self, account_id: &str) -> Result<AccessToken, String> {
        self.manager.acquire(account_id).await.map_err(|error| {
            self.keep_landed_mark(account_id, &error);
            format!("acquire: {error}")
        })
    }

    async fn permit(&self) -> SemaphorePermit<'_> {
        self.semaphore
            .acquire()
            .await
            .expect("usage semaphore is never closed")
    }

    async fn send_read(
        &self,
        kind: ControlKind,
        endpoint: &'static str,
        bearer: &str,
        permit: SemaphorePermit<'_>,
    ) -> Result<(ResponseHead, Bytes), PollFault> {
        let send = || {
            let request = control_request(self.profile, kind, Some(bearer), None);
            self.control
                .send(request, kind.host(self.profile), FETCH_TIMEOUT)
        };
        let sent = match send().await {
            // The whole request did not leave on the first try, so the endpoint counted none and a second try doubles
            // none.
            Err(TransportError::Unreachable(_)) => send().await,
            sent => sent,
        };
        drop(permit);
        sent.map_err(|error| transport_fault(endpoint, &error.to_string()))
    }

    /// A profile read or a limit resets read under the account's shared backoff, with `before_send` run once the token
    /// and the permit are held, ahead of the read's first try.
    async fn read_control<T>(
        &self,
        account_id: &str,
        kind: ControlKind,
        endpoint: &'static str,
        hold: &'static str,
        before_send: impl FnOnce() -> T,
    ) -> Result<(T, Bytes), UsageError> {
        let token = self
            .acquire_token(account_id)
            .await
            .map_err(UsageError::Unavailable)?;
        let permit = self.permit().await;
        let noted = before_send();
        let (head, body) = self
            .send_read(kind, endpoint, token.secret.expose(), permit)
            .await
            .map_err(UsageError::Fault)?;
        if head.status == 429 {
            // The hold runs from the answer's arrival, as a usage 429's does, so the credential and permit waits
            // never eat into it.
            let received = self.stamp();
            self.rate_limited(
                account_id,
                hold,
                received,
                retry_after_ms(&head, received.wall, BACKOFF_CAP_MS),
            );
            return Err(UsageError::Unavailable(format!(
                "{endpoint} request rate limited"
            )));
        }
        if head.status != 200 {
            return Err(UsageError::Fault(status_fault(endpoint, head.status)));
        }
        Ok((noted, body))
    }

    async fn fetch_and_cache(&self, account_id: &str) -> FetchOutcome {
        let now = self.monotonic_now();
        if let Some(held) = self.held(account_id, now) {
            return Ok((held, None));
        }
        let started = self.identity(account_id);
        let (read_at, result) = self.fetch(account_id, started.unwrap_or_default()).await;
        let ended = self.identity(account_id);
        self.commit(account_id, read_at, started != ended, ended, result)
    }

    /// The attempt's instant with its result: the send's, read once the credential and the concurrency permit
    /// are held, since a request that completes during those waits is already in what the endpoint answers and
    /// the router drops a charge only up to the reading's instant, and the failure's own when no request went out. The
    /// instant is the first try's, so a charge that lands ahead of a second try stays beside an answer that holds it,
    /// until the next reading. A 401 is fenced on `lineage`, the account's at the fetch's start, and the acquired
    /// token's generation.
    async fn fetch(
        &self,
        account_id: &str,
        lineage: Identity,
    ) -> (i64, Result<ParsedUsage, FetchFailure>) {
        let token = match self.acquire_token(account_id).await {
            Ok(token) => token,
            Err(message) => return ((self.clock)(), Err(FetchFailure::Message(message))),
        };
        let permit = self.permit().await;
        let sent_at = (self.clock)();
        let fence = lineage.at(token.generation);
        let result = self
            .request_usage(token.secret.expose(), fence, permit)
            .await;
        let gap = result.as_ref().ok().and_then(|parsed| {
            let limits = parsed.fable_window.as_ref()?.utilization?;
            let overage_included = parsed.overage_included.as_ref()?.utilization?;
            ((limits - overage_included).abs() > FABLE_WEEK_GAP_POINTS)
                .then_some((limits, overage_included))
        });
        if let Some((limits_percent, overage_included_percent)) = gap {
            tracing::warn!(
                account = %account_id,
                limits_percent,
                overage_included_percent,
                "the usage body's two readings of the Fable week differ by more than {FABLE_WEEK_GAP_POINTS} points"
            );
        }
        (sent_at, result)
    }

    async fn request_usage(
        &self,
        bearer: &str,
        fence: Refused,
        permit: SemaphorePermit<'_>,
    ) -> Result<ParsedUsage, FetchFailure> {
        let (head, body) = self
            .send_read(ControlKind::Usage, USAGE_ENDPOINT, bearer, permit)
            .await
            .map_err(|fault| FetchFailure::Issue(PollIssue::Fault(fault)))?;
        if head.status == 429 {
            let received = self.stamp();
            return Err(FetchFailure::RateLimited {
                received,
                retry_after: retry_after_ms(&head, received.wall, BACKOFF_CAP_MS),
            });
        }
        if head.status != 200 {
            return Err(usage_refusal(head.status, &body, fence));
        }
        parse_usage(&body).map_err(|error| FetchFailure::Message(format!("parse: {error}")))
    }

    /// A result whose identity moved between the fetch's start and its completion belongs to a holder that has
    /// already been replaced (a disconnect, a new pairing, or a delete and a new account under the id), so it
    /// is discarded instead of cached; the caller gets whatever was cached before, unchanged.
    fn commit(
        &self,
        account_id: &str,
        fetched_at: i64,
        identity_changed: bool,
        ended: Option<Identity>,
        result: Result<ParsedUsage, FetchFailure>,
    ) -> FetchOutcome {
        let (outcome, edge) = {
            let mut cache = self.cache.lock().expect(LOCK_POISONED);
            let (outcome, edge) = self.commit_in(
                &mut cache,
                account_id,
                fetched_at,
                identity_changed,
                ended,
                result,
            );
            (outcome, self.backoff_hook(edge))
        };
        announce(edge);
        outcome
    }

    fn backoff_hook(&self, edge: Option<BackoffEdge>) -> Option<(BackoffHook, BackoffEdge)> {
        let edge = edge?;
        let hook = self.on_backoff.lock().expect(LOCK_POISONED).clone()?;
        Some((hook, edge))
    }

    fn commit_in(
        &self,
        cache: &mut HashMap<String, CachedEntry>,
        account_id: &str,
        fetched_at: i64,
        identity_changed: bool,
        ended: Option<Identity>,
        result: Result<ParsedUsage, FetchFailure>,
    ) -> (FetchOutcome, Option<BackoffEdge>) {
        if identity_changed {
            // A hold armed while this fetch was out still marks the answer, as on every other path; an entry an
            // earlier holder of the id left behind is nobody's answer.
            let now = self.monotonic_now();
            let outcome = match cache.get(account_id) {
                Some(entry) if Some(entry.identity) != ended => {
                    Err("account identity changed while fetching usage".to_string())
                }
                Some(entry) if entry.held_until(now).is_some() => Ok(entry.held_answer()),
                Some(entry) => Ok(entry.snapshot.clone()),
                None => Err("account identity changed while fetching usage".to_string()),
            };
            // What the fetch found is about the holder it started under, which no longer stands.
            return (outcome.map(|snapshot| (snapshot, None)), None);
        }
        // A hold armed while this fetch was out belongs to the account rather than to the snapshot it is
        // stored beside, so replacing the entry never shortens it.
        let (held, held_by) = cache
            .get(account_id)
            .map(|entry| (entry.not_before, entry.held_by))
            .unwrap_or((None, USAGE_ENDPOINT));
        match result {
            Ok(parsed) => {
                let snapshot = UsageSnapshot {
                    account_id: account_id.to_string(),
                    identity_generation: ended.unwrap_or_default().lifecycle_generation,
                    fetched_at,
                    windows: parsed.windows,
                    fable_window: parsed.fable_window,
                    extra_usage: parsed.extra_usage,
                    raw_keys: parsed.raw_keys,
                    error: None,
                    spend: parsed.spend,
                    fable_week_share: parsed.fable_week_share,
                };
                let edge = cache.get(account_id).and_then(|entry| {
                    entry.backoff_since.map(|since| BackoffEdge::Ended {
                        account_id: account_id.to_string(),
                        at: fetched_at,
                        since,
                        attempts: entry.rate_limited_in_a_row,
                        resumed_at: fetched_at,
                        cause: BackoffEndCause::CleanPoll,
                    })
                });
                cache.insert(
                    account_id.to_string(),
                    CachedEntry {
                        fetched_at,
                        identity: ended.unwrap_or_default(),
                        not_before: held,
                        snapshot: snapshot.clone(),
                        held_by,
                        backoff_since: None,
                        last_clean_at: Some(fetched_at),
                        last_error: None,
                        last_outcome: PollOutcome::Clean,
                        rate_limited_in_a_row: 0,
                    },
                );
                (Ok((snapshot, None)), edge)
            }
            Err(failure) => {
                let previous = cache.get(account_id);
                let (backoff_since, last_clean_at, rate_limited_in_a_row, identity) = previous
                    .map(|entry| {
                        (
                            entry.backoff_since,
                            entry.last_clean_at,
                            entry.rate_limited_in_a_row,
                            entry.identity,
                        )
                    })
                    .unwrap_or((None, None, 0, ended.unwrap_or_default()));
                let previous = previous.map(|entry| entry.snapshot.clone());
                let (message, rate_limited, issue) = match failure {
                    FetchFailure::Message(message) => (message, None, None),
                    FetchFailure::RateLimited {
                        received,
                        retry_after,
                    } => (
                        "usage request rate-limited".to_string(),
                        Some((received, retry_after)),
                        None,
                    ),
                    FetchFailure::Issue(issue) => (issue.text(), None, Some(issue)),
                };
                let last_error = Some(message.clone());
                let snapshot = match previous {
                    // The snapshot's timestamp says when its windows were read, and a failed attempt read
                    // none, so it keeps the one from the last success rather than passing stale quota off as
                    // freshly fetched. The cache entry's own timestamp is this attempt's, which the poll's
                    // standing answers as its last attempt.
                    Some(previous) => UsageSnapshot {
                        error: Some(message),
                        ..previous
                    },
                    None => empty_snapshot(
                        account_id,
                        ended.map(|identity| identity.lifecycle_generation),
                        fetched_at,
                        message,
                    ),
                };
                let mut entry = CachedEntry {
                    fetched_at,
                    identity,
                    not_before: held,
                    snapshot: snapshot.clone(),
                    held_by,
                    backoff_since,
                    last_clean_at,
                    last_error,
                    last_outcome: PollOutcome::Failed,
                    rate_limited_in_a_row,
                };
                let edge = rate_limited.and_then(|(received, retry_after)| {
                    entry.rate_limited(account_id, USAGE_ENDPOINT, received, retry_after)
                });
                cache.insert(account_id.to_string(), entry);
                (Ok((snapshot, issue)), edge)
            }
        }
    }

    /// Counts a 429 of the profile read or the limit resets read against the account without touching the snapshot,
    /// so a usage fetch after this waits as a usage 429 would have made it wait.
    fn rate_limited(
        &self,
        account_id: &str,
        endpoint: &'static str,
        at: Stamp,
        retry_after: Option<i64>,
    ) {
        let edge = {
            let (mut cache, holder) = self.cache_for_first_entry(account_id);
            let edge =
                Inner::rate_limited_in(&mut cache, account_id, holder, endpoint, at, retry_after);
            self.backoff_hook(edge)
        };
        announce(edge);
    }

    fn rate_limited_in(
        cache: &mut HashMap<String, CachedEntry>,
        account_id: &str,
        holder: Option<Identity>,
        endpoint: &'static str,
        at: Stamp,
        retry_after: Option<i64>,
    ) -> Option<BackoffEdge> {
        match cache.get_mut(account_id) {
            Some(entry) => entry.rate_limited(account_id, endpoint, at, retry_after),
            None => {
                let mut entry =
                    Inner::first_entry(account_id, holder, at.wall, "no usage fetched yet");
                let edge = entry.rate_limited(account_id, endpoint, at, retry_after);
                cache.insert(account_id.to_string(), entry);
                edge
            }
        }
    }
}

/// Hands an edge to its hook. The caller has released the cache lock.
fn announce(edge: Option<(BackoffHook, BackoffEdge)>) {
    if let Some((hook, edge)) = edge {
        hook(edge);
    }
}
