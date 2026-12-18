//! The routing log: the merged page of decisions and events under the view's filters, and one decision's record.

use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use phoebis_ledger::{
    decision_record, list_routing_log, DecisionListRow, Direction, EventListRow, LogKinds,
    RoutingLogCursor, RoutingLogFilter, RoutingLogRow,
};
use phoebis_routing::HOUR_MS;
use serde_json::{json, Map, Value};
use utoipa::ToSchema;

use crate::analytics::ledger_failure;
use crate::openapi::{DirectionWords, ErrorBody, LedgerFailure};
use crate::requests::{list_param, text_param};
use crate::routes::{failure, AdminQuery};
use crate::AdminState;

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 200;

/// A value that parses as an integer is Unix milliseconds, else an RFC 3339 instant.
fn time(raw: Option<&str>, name: &'static str) -> Result<Option<i64>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if let Ok(ms) = raw.parse::<i64>() {
        return Ok(Some(ms));
    }
    jiff::Timestamp::from_str(raw)
        .map(|t| Some(t.as_millisecond()))
        .map_err(|_| format!("{name} is not a time"))
}

/// The routing decisions and the events of a range, merged into one page, newest first by default and oldest first
/// under `dir=asc`.
#[derive(serde::Serialize, ToSchema)]
pub(crate) struct RoutingLog {
    /// At one `at`, the decisions before the events, and after them under `dir=asc`. Each row's `type` is `decision`
    /// or `event`.
    #[schema(value_type = Vec<Row>)]
    rows: Vec<PageRow>,
    /// Set only while a row lies past the page. A page of exactly `limit` rows with none beyond answers null.
    pub next_cursor: Option<String>,
    /// The rows under the whole filter, past the page too. Answered under a `request` filter alone.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub counts: Option<Counts>,
}

/// One row of the page as the route answers it, so an event serializes straight from its typed row with no `Value`
/// between.
#[derive(serde::Serialize)]
#[serde(untagged)]
enum PageRow {
    Decision(Value),
    Event(Box<EventRow>),
}

/// One row of the page.
// Declared for the document, since the route answers its rows as `PageRow`.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(untagged)]
pub(crate) enum Row {
    Decision(Box<DecisionRow>),
    Event(Box<EventRow>),
}

/// A decision row. The route answers values and no words: the console labels `by` and each `fact` key. An
/// exhausted row after a hold whose bound ran out reads `held`, the wait, and `answer`, the status the client got,
/// with a null `unit`. A request that passed an account over at its cap after a wait that freed, as when another
/// request took the freed slot, reads the same `answer`.
// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionRow {
    /// `decision`.
    #[serde(rename = "type")]
    #[schema(example = "decision")]
    pub kind_of_row: String,
    pub request_id: String,
    pub seq: u32,
    /// The wire attempt the decision dispatched.
    pub attempt: u32,
    /// The request's attempts, null until its row lands.
    pub attempt_count: Option<u32>,
    pub at: i64,
    pub kind: String,
    pub probe: bool,
    pub key_id: Option<String>,
    pub pool_id: Option<String>,
    /// The client's own session.
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub account_id: Option<String>,
    /// The account a move took the session from: a rule's move, a failover's landing, or a placement that replaced a
    /// live pin on another account. Null on every other decision, a placement after an idle expiry among them.
    pub from_account_id: Option<String>,
    /// What decided the row.
    pub by: SummaryBy,
    /// One to three pairs.
    pub fact: Vec<SummaryFact>,
    #[schema(required = true)]
    pub rule: Option<String>,
    pub strategy: String,
    /// `[group, priority, overage_bit]`.
    #[schema(value_type = Option<Vec<u64>>, required = true)]
    pub tier: Option<(u8, u32, u8)>,
    #[schema(required = true)]
    pub rung: Option<SummaryPlacement>,
    #[schema(required = true)]
    pub score: Option<SummaryScore>,
    #[schema(required = true)]
    pub runner_up: Option<SummaryScore>,
    /// How many candidates the choice passed over.
    pub skipped: u32,
    #[schema(required = true)]
    pub warmth: Option<SummaryWarmth>,
    #[schema(required = true)]
    pub hold: Option<SummaryHold>,
    #[schema(required = true)]
    pub exhaustion: Option<SummaryExhaustion>,
    #[schema(required = true)]
    pub refusal: Option<SummaryRefusal>,
    pub fast: bool,
    /// `hit`, `read_tokens`, `promised_tokens` and `input_tokens` of the attempt that answered, read as the
    /// record's completion reads it. Null until that attempt has usage.
    pub cache: Option<CacheFacts>,
    /// That attempt's upstream status. Null for a decision that dispatched nothing or one still running.
    pub status: Option<u16>,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryBy {
    /// `rule`, `rung`, `strategy`, `hold`, `exhaustion`, `refusal` or `none`.
    #[schema(example = "rule")]
    pub kind: String,
    /// The rule's, the rung's, the strategy's, the hold's place, the exhaustion's kind or the refusal's kind.
    pub value: String,
    /// `[group, priority, overage_bit]`.
    #[schema(value_type = Option<Vec<u64>>)]
    pub tier: Option<(u8, u32, u8)>,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryFact {
    pub key: String,
    pub value: FactValue,
    /// `ms`, `tokens`, `percent`, `percent_per_hour`, `usd`, `time`, `count` or `text`, how the value is drawn.
    #[schema(example = "ms")]
    pub unit: Option<String>,
    /// Where the value names one, else null.
    pub entity: Option<FactEntity>,
}

/// A fact's value in its bare JSON form: a boolean, a number, a word or a list of words.
// Declared for the document, since the route answers a decision row as a JSON value.
pub(crate) struct FactValue;

// JSON Schema counts a whole value as a number, so separate `integer` and `number` members would both match it and
// fail `oneOf`, and one `number` member takes both.
impl utoipa::PartialSchema for FactValue {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        use utoipa::openapi::schema::{ArrayBuilder, ObjectBuilder, OneOfBuilder, Schema, Type};
        Schema::OneOf(
            OneOfBuilder::new()
                .item(ObjectBuilder::new().schema_type(Type::Boolean))
                .item(ObjectBuilder::new().schema_type(Type::Number))
                .item(ObjectBuilder::new().schema_type(Type::String))
                .item(ArrayBuilder::new().items(ObjectBuilder::new().schema_type(Type::String)))
                .description(Some(
                    "A fact's value in its bare JSON form: a boolean, a number, a word or a list of words.",
                ))
                .build(),
        )
        .into()
    }
}

impl ToSchema for FactValue {}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FactEntity {
    /// One of `account`, `key`, `pool` or `model`.
    #[schema(example = "account")]
    pub kind: String,
    pub id: String,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryScore {
    pub account_id: String,
    pub score: f64,
    pub unit: String,
}

/// Where a fresh placement's account came from.
// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryPlacement {
    /// `content` (the deepest message boundary), `static` (the deepest static boundary) or `with_main` (the parent
    /// agent's pin, or another agent's pin of the session when every account was at its cap).
    #[schema(example = "content")]
    pub rung: String,
    /// The matched boundary's depth, 0 for `with_main`.
    pub depth: u32,
    /// The prefix size the entry promised, 0 for `with_main`.
    pub prefix_tokens: u64,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryWarmth {
    pub verdict: String,
    pub cause: String,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryHold {
    pub account_id: String,
    pub cohort: Option<String>,
    pub bound_ms: i64,
    /// `cap` for a hold on a slot, `reset` for a pin's wait in place on a spent window or on the window of a line
    /// that closes its account, each about to reset, `slow_down` for a slowed pin's wait before its head, `rewrite`
    /// for a moved pin's wait for the head of the request that carried the move.
    #[schema(example = "cap")]
    pub reason: String,
    /// The instant the request waits for: under `reset` the later of the latest reset among the account's spent
    /// windows and the windows of the line that closes it, and the end of the account's cooldown, under `slow_down`
    /// the pin's deadline, under `rewrite` the first request's dispatch plus the pool's hold cap. Null under `cap`.
    pub until: Option<i64>,
    /// The factor the hold was sized from: the account's factor pulled toward 1 by the ramp, the shed line's `ramp`.
    /// Set under `slow_down`, null otherwise.
    pub factor: Option<f64>,
    /// The speed the account's holds realize together. Set under `slow_down`, null otherwise.
    pub speed: Option<f64>,
    /// The account's stretch at the read. Set under `slow_down`, null otherwise.
    pub stretch_ms: Option<i64>,
    /// The pool's `slow_down_stretch_seconds`. Set under `slow_down`, null otherwise.
    pub threshold_ms: Option<i64>,
    /// The pin's cycle the hold was sized from. Set under `slow_down`, null otherwise.
    pub cycle_ms: Option<i64>,
    /// The request whose head the hold waited for. Set under `rewrite`, absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub waits_for: Option<String>,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryExhaustion {
    pub kind: String,
    pub deadline: Option<i64>,
    pub window: Option<String>,
    pub reason: Option<String>,
    /// On a `pinned` exhaustion, the standing a probe was answered on: `attempted`, `budget_unknown`, `cooldown`,
    /// `credits`, `no_pin`, `operator`, `overage`, `pin_moved`, `spent` or `subscription_ended`. On a `protected`
    /// exhaustion, the word of the line whose window ends first: `at_ceiling` or `fable_reserved`. Null on every other
    /// kind.
    pub obstacle: Option<String>,
    /// The HTTP status of the exhaustion's answer. Absent on a row of an earlier build.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub status: Option<u16>,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SummaryRefusal {
    /// The refusal's kind: `key` for the router's own refusals, a resolve refusal among them, `client` for the relay's
    /// drift and contract refusals, `guardrail` for a guardrail's block.
    pub kind: String,
    /// The refusal's structured word: a key refusal's variant in snake case, `model_not_allowed` for a resolve
    /// refusal, `contract` for the relay's refusal of a Claude Code request that lacks an item of the contract, `drift`
    /// for the relay's refusal of a drifted client, `guardrail_blocked` for a guardrail's block.
    pub code: String,
    pub reason: String,
}

// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CacheFacts {
    pub hit: bool,
    pub read_tokens: u64,
    pub promised_tokens: Option<u64>,
    pub input_tokens: u64,
}

/// An event row.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct EventRow {
    /// `event`.
    #[serde(rename = "type")]
    #[schema(example = "event")]
    pub kind_of_row: String,
    /// The row's id.
    pub id: i64,
    pub at: i64,
    pub kind: String,
    pub account_id: Option<String>,
    pub key_id: Option<String>,
    pub pool_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub request_id: Option<String>,
    pub actor: Option<String>,
    /// The object, decoded.
    #[schema(value_type = Option<Object>)]
    pub detail: Value,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Counts {
    pub decisions: u64,
    pub events: u64,
}

/// The record of the request's decision `seq`, counted from 1 in the order the router answered it: a hold and the
/// placement after its wait are two decisions of one attempt. Record v3 decoded, with `request_id` and `seq` ahead
/// of it. The record holds what the engine read, in the order it read it, and what it wrote. Every entity is its
/// id, and no credential, token or message content is in it.
// The served document reads the type's schema, and no route builds a value.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct DecisionRecord {
    pub request_id: String,
    pub seq: u32,
    /// 3.
    pub version: u32,
    /// `request_id`, `attempt`, `seq`, `at`, `received_at` (when the relay received the request, the same on every
    /// selection of it, a refusal's `at`), `key_id`, `key_generation`, `pool_id`, `session_id`, `agent_id`,
    /// `parent_agent_id`, `client_class`, `request_class`, `canonical_model`, `lane` (`speed`, `thinking`, `effort`),
    /// `flags` (`fast`, `count`, `probe`, `portable`, `marker`, `context_compacted`), `chain` (`static_boundaries` and
    /// `boundaries`, the chains' lengths, and `static_hash`), `attempted` (the accounts already tried), `holds` (each
    /// `account_id`, `cohort`, `held_ms`, `attempt`, `seq` (the decision that held), `ran_out` (the wait's bound ran
    /// out with no slot freed), `reason` (`cap` for a slot, `reset` for a pin's wait in place on a spent window or on
    /// the window of a line that closes its account, each about to reset, `slow_down` for a slowed pin's wait before
    /// its head, `rewrite` for a moved pin's wait for the head of the request that carried the move), `until` (the
    /// instant the wait ends: the latest of those resets, the pin's slow-down deadline, the rewrite's bound, or
    /// under `cap` the admission once a slot freed, null where the wait ran out), `waits_for` (the request whose head a
    /// `rewrite` hold waited for, absent under the other reasons)),
    /// `registry_revision`, `body_tokens` (the relay's estimate of the body's prompt tokens, which a fresh session's
    /// rewrite reads, null on a refusal).
    ///
    /// A refusal's `request` block reads what the refusal site held. A refusal of the router's own carries the
    /// request's `parent_agent_id`, `request_class`, `lane`, `flags` (a keepalive probe's `flags.probe` among
    /// them), `chain`, `attempted` and `holds`. The relay records three refusals before any selection: a client drift
    /// leaves `request_class` and `flags` at their empty values, a contract refusal and a guardrail's block
    /// carry the request's `request_class` and `flags.count` and `flags.probe`, and each of the three leaves
    /// `parent_agent_id`, `lane`, `chain`, `attempted` and `holds` at their empty values.
    #[schema(value_type = Object)]
    pub request: Value,
    /// The pin as the selection found it: `found` (`live`, `expired_idle`, `left_pool` or `none`), `account_id`,
    /// `epoch`, `incarnation`, `created_at`, `last_used_at`, `last_refresh_at`, `idle_ms`, `refresh_age_ms`,
    /// `lane`, `shed` (`from`, `at`, `reason`: `round` for a shedding round's move, the failover's word `cooldown`,
    /// `fast_lane` or `mark` for its landing), `marked`, `warmth` (`refresh`, `cold` or `untouched`), `warmth_cause`,
    /// `released` (the reasons a pin was let go), `marked_at`, `marked_on` and `marked_window` (the shedding mark the
    /// row carries: when it was made, the account and the window whose trigger made it, null without one), `cycle_ms`
    /// (the pin's cycle, the count-weighted mean of its last eight gaps between a dispatch and the next arrival, null
    /// until a gap under the pool's burn average has been measured), `slow_down_until` (the end of the slow-down hold
    /// standing on the pin, null with none). Null for a request that pins nothing, with `pin_reason` beside it.
    #[schema(value_type = Option<Object>)]
    pub pin: Option<Value>,
    /// `not_looked_up` for a refusal, which precedes the pin lookup, `pinning_off`, or `classifier` for the client's
    /// classifier call, which runs without a pin. Such a call's `pin` walk step reads `none` with the facts `reason`
    /// (`classifier`), `judged_agent` and `judged_model` (the turn the call judges, absent with no turn), `judged` (the
    /// account that turn's stream ended on, or the one its pin stands on where no end is recorded, `none` with no turn
    /// to judge) and `direction` (`turn_account`, `pin_account` or `strategy`, where the call went), or the fact
    /// `credit` in its place where a fallback credit directed the call.
    #[schema(example = "pinning_off")]
    pub pin_reason: Option<String>,
    /// The values that entered the decision, each named by the `PoolRow` field it is read from: `strategy`,
    /// `prefer_subscription`, `overage_policy`, `affinity_ttl_seconds`, `affinity_mode`, `session_placement`,
    /// `min_shared_prefix_tokens`, `subagent_placement`, `five_hour_ceiling`, `weekly_ceiling`, `load_shedding`,
    /// `protect_fable_allowance`, `migrate_when_spent`, `overage_move_grace_minutes`, `wind_down_minutes`,
    /// `return_to_plan`, `return_to_plan_dwell_seconds`, `shed_cap`, `burn_average_seconds`, `shed_dwell_seconds`,
    /// `warm_sessions`, `slow_down`, `slow_down_stretch_seconds`, `slow_down_hold_seconds`, `in_flight_cap`,
    /// `retry_in_place_seconds`, `pool_updated_at`. A record names the pool option `five_hour_shedding`
    /// `load_shedding`, the name that the store keeps. A record of a release up to 0.3.3 holds
    /// `fable_reservation_shedding` in the place of `protect_fable_allowance`. Null for a refusal whose key or pool the
    /// registry no longer holds.
    #[schema(value_type = Option<Object>)]
    pub settings: Option<Value>,
    /// One per pool member, eligible or not, in the pool's order: `account_id`, `incarnation`, `kind`,
    /// `plan_tier`, `enabled`, `state`, `priority`, `tier` (`[group, priority, overage_bit]`), `in_overage`,
    /// `overage` (`since`, `reset`, `source`, `observed_at`), `in_flight`, `in_flight_cap`, `windows` (by window
    /// name, each `utilization`, `reset`, `source` (`head`, `poll`, `predicted` or `stored`), `observed_at`,
    /// `age_ms`, `ahead`, `projection` and `horizon` (the projection at the window's horizon, a plan window's alone),
    /// `demand` (the 5-hour window's demand of a subscription member, the pins' burn over the account's realized speed
    /// with the live bookings' burn added undivided, in share per hour, null on every other window),
    /// `reserved` (the live bookings' rewrite the prediction carries)), `allowance_known`, `pace` (`remaining`,
    /// `reset`, `end`, `deadline`, `hours`, `score`, `window` (the window the score read, `seven_day` or the model's
    /// week such as `seven_day_fable`, null for an API key member), `burn` (the burn the score subtracts, share per
    /// hour), `fable_reservation` (the share of the member's 7-day room the score held back for the Fable week: on a
    /// pool whose `protect_fable_allowance` is `steer` or `refuse` the whole Fable room on a member open to the request
    /// and the forecast of its Fable use on a closed one, on a pool at `off` the forecast on each member, null where no
    /// reservation applies), under Pace alone), `budget` (each `period`, `budget_usd`, `spent_usd`,
    /// `period_start`, `period_end`, `observed_at`), `cooldowns` (each `scope`, `reason`, `window`, `until`,
    /// `blocking`), `credits` (`enabled`, `disabled_reason`, `utilization`, `observed_at`, `blocked`), `term` (`since`,
    /// `trial_ends_at`, `canceled`, `ends_at`, `winding_down`, `ended`), `prefix` (per rung the deepest entry the walk
    /// visited, `content` and `static`, and apart from it the entry the rung accepted, `content_match` and
    /// `static_match`, each `hash` (64 lowercase hex characters, the boundary as the cache map keys it), `depth`,
    /// `prefix_tokens`, `written_at`, `ttl_ms`, `live`, `refused_by`, the gate that refused it, and beside the four
    /// `with_main`), `obstacle` (`name`, `reason` (a cooldown's or a credits refusal's reason, and for `budget` the
    /// period of the reached budget that ends last, `day` or `month`), `scope` (a cooldown's scope word, null
    /// elsewhere), `window`, `until`), `closed` (the line that closes the member to the request, null for a member at
    /// no line and for a request sent fast, a token count, a keepalive probe and a marked classifier call: `line`
    /// (`at_ceiling` at the ceiling line, where a weekly window that the request draws reads at or over the pool's
    /// `weekly_ceiling` under 1.0, else `fable_reserved` at the Fable line, where on a pool whose
    /// `protect_fable_allowance` is `steer` or `refuse` the 7-day room of a request of a model other than Fable reads
    /// under the cost model's Fable week factor times the Fable week left, with the 7-day window under 1.0, and a
    /// member that a line closed stays closed while its reading stays within two points of the line), `window` (the
    /// closing window that resets last, `seven_day` at the Fable line), `until` (that window's reset, null where no
    /// closing window names one), `since` (when a decision first read the member at the line on that window), at the
    /// ceiling line `prediction` (that window's prediction) and `ceiling` (the pool's `weekly_ceiling`), and at the
    /// Fable line `room` (1 less the 7-day prediction) and `figure` (the week factor times the Fable week left)),
    /// `partition` (the partition that dropped the member: `at_cap`, `at_ceiling`, `fable_reserved`, `no_fit`, `spent`
    /// or `winding_down`, where a line's partition names a member that holds no allowance `spent`), `rank`, `score`,
    /// `verdict` (`chosen`, `renewed`, `held_on`, `source`, `destination`, `eligible`, `ranked`, `out` or
    /// `not_needed`), `runway_ms`, `fit` (`at_ceiling`, `ending`, `fable_reserved`, `fits`, `least_bad`, `rewrite_only`
    /// or `spent`) and `binding` (the request's fit where a move's gate or the `no_fit` partition read it, the runway
    /// null when unbounded, on a placement a `least_bad` row's runway to 1.0 and its window, and an `at_ceiling`,
    /// `ending`, `fable_reserved` or `spent` row's null runway and window, where a member that holds no allowance reads
    /// `spent` in place of `least_bad` or `ending`, and a member that a line closed reads the word of its partition,
    /// `at_ceiling`, `fable_reserved` or `spent`),
    /// `burn` (the pins' burn by plan window, share per hour), `factor` (the member's slow-down factor as the last
    /// pinned selection on it read it, null with no read or on a pool whose slow-down is off).
    #[schema(value_type = Vec<Object>)]
    pub candidates: Vec<Value>,
    /// The steps in the order the engine ran them, each `step`, `verdict` and `facts`, each fact `key`, `value`,
    /// `account_id`, `unit`. The `partitions` step's facts `at_ceiling` and `fable_reserved` are each the count of the
    /// members that the line passed over, `fell_through` where a line that steers the request would have left no
    /// member, or `off` for a request sent fast, a token count, a keepalive probe and a marked classifier call,
    /// `at_ceiling` also on a pool at a `weekly_ceiling` of 1.0, and `fable_reserved` also on a pool whose
    /// `protect_fable_allowance` is `off` and for a request judged in a model's own week, such as a Fable request. A
    /// line that refuses the request, the ceiling line and on a pool at `refuse` the Fable line for a request other
    /// than an auxiliary call, drops each member it closes and never falls through. The `move:spent` step carries the
    /// fact `line` (`at_ceiling` or `fable_reserved`) beside `holds_allowance` false where a line alone closed the
    /// pin's account, at `held`, at `fired` and at `no` with `no_destination`, and no such fact at a spent window.
    #[schema(value_type = Vec<Object>)]
    pub walk: Vec<Value>,
    /// `kind`, `account_id`, `from_account_id`, `upstream_model`, `tier`, `strategy`, `rule`, `rung` (`rung`,
    /// `depth`, `prefix_tokens`), `in_overage`, `pin_written` (`action`, `epoch`, `lane`, `refresh_stamped`,
    /// `hashes_stamped`), `pin_events` (each `kind`, `reason`), `hold` (`account_id`, `cohort`, `bound_ms`,
    /// `reason` (`cap`, `reset`, `slow_down` or `rewrite` for a moved pin's wait for the head of the request that
    /// carried the move), `until` (the end of a reset's wait, the pin's slow-down deadline, or the rewrite's bound),
    /// `waits_for` (under `rewrite` the request whose head the hold waited for, absent otherwise), and under
    /// `slow_down` the read the hold was sized from, null otherwise: `factor`, `speed` (the speed the account's holds
    /// realize together), `stretch_ms`, `threshold_ms` and `cycle_ms` (the pin's cycle)), `exhaustion` (`kind`,
    /// `deadline`, `window`, `reason`, `obstacle` (on a `pinned` exhaustion the standing a probe was answered on:
    /// `attempted`, `budget_unknown`, `cooldown`, `credits`, `no_pin`, `operator`, `overage`, `pin_moved`, `spent` or
    /// `subscription_ended`, with `deadline` filled on `cooldown`, `overage` and `spent`, and on a `protected`
    /// exhaustion, whose earliest end is that of a line that refuses the request, the line's word, `at_ceiling` or
    /// `fable_reserved`, beside the line's window and its reset as `deadline`), `status` (the HTTP status of the
    /// exhaustion's answer, absent on a record of an earlier build)), `refusal` (`kind`, `code`, `reason`),
    /// `cohort_hold` (`waited_on`, `cohort`, `held_ms` (every wait summed), `waits` (each `reason`, `cap`, `reset`,
    /// `slow_down` or `rewrite`, and its `held_ms`)), `shed_marks`, `mark_cleared` (`reason`, `marked_at`,
    /// `marked_on`, `marked_window`, `projection`, `stretch_ms` and `threshold_ms` (the stretch and the threshold the
    /// heal read where a 5-hour mark healed on its stretch), and `limit` (the line the healing projection read at or
    /// under: 1.0 at the wall, the pool's ceiling at the five-hour bound and where the stretch test's projection of a
    /// 5-hour mark read at or under it, null where the heal read the stretch, where no test reads the window on the
    /// account any more, and under `moved` and `released`, absent on a row of an earlier build)), `reservation`
    /// (`account_id`, `rewrite` and `burn` by plan window, the burn per hour, `expires_at`, null for a decision that
    /// booked nothing), `cause` (why the failover this decision lands moved the session: a cooldown's `scope`,
    /// `reason` and `window`, or a mark's `state` and `cause`, null for every other decision), `completion`.
    ///
    /// A refusal's `code` is its structured word beside the display `reason`: `disabled`, `expired`,
    /// `pool_disabled`, `pool_missing`, `replaced`, `revoked` or `unknown` for a key refusal, `model_not_allowed`
    /// for a key or pool that no longer admits the request's model, and `drift` for the relay's refusal of a
    /// drifted client.
    ///
    /// `completion` is null for a decision that dispatched nothing (a hold, an exhaustion, a refusal). For a placement,
    /// a renewal or a move it reads the attempt that answered for the decision: the newest attempt on the decision's
    /// account at or after the decision's own, so a retry in place reads the pass that answered. A decision the request
    /// moved past on the same attempt (a credential failure that fails over before dispatching) reads no answer, its
    /// fields null, since the attempt that answered ran on another account. It carries `status`, `cache_read_tokens`
    /// and `input_tokens` (null until the attempt has usage), `cache_write_tokens` (the attempt's 5-minute and 1-hour
    /// cache writes summed, null until the attempt has usage), `promised_tokens` (the matched rung's prefix, null
    /// without a rung), `hit` (as `GET /admin/analytics/placements` counts it: a `content` rung reads up to its
    /// promise, any other decision reads anything, null until the attempt has usage), `held_ms` (every wait of the
    /// request, for a slot, a reset or the slow-down, summed, null for a request never held), `freed` (whether the
    /// request waited on the account this decision placed on, so its wait ended in that slot), `cache_map_written` (the
    /// cache-map entries the answer wrote, each `tier`, `depth`, `prefix_tokens`, `ttl_ms`, `account_id`, null until
    /// the answer ends), `completed_at`, and `input_transformations` (the blocks the answer dropped, as the attempt's
    /// `response` answers them on the request routes, null until the answer ends).
    #[schema(value_type = Object)]
    pub outcome: Value,
}

/// `GET /admin/routing-log`'s query. Any other key is refused.
// Refused rather than ignored, so a link built for another view never reads as a filter that took.
#[derive(serde::Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
#[into_params(parameter_in = Query)]
pub(crate) struct RoutingLogQuery {
    /// A comma list of ids. Matches a decision's source (`from_account_id`) as well as the account it placed on, and
    /// an event's account as well as the account a pin move left.
    pub accounts: Option<String>,
    /// The decisions and the events whose agent id equals the value, literally, so an event that names no agent is
    /// left out. Combines with `session` and every other filter.
    pub agent_id: Option<String>,
    /// The `next_cursor` of the page before under the same `dir`, `<at>:<rank>:<id>`.
    pub cursor: Option<String>,
    /// `desc` (the default), newest first, or `asc`, oldest first.
    #[param(value_type = Option<DirectionWords>, inline)]
    pub dir: Option<Direction>,
    /// An RFC 3339 instant such as `2026-09-16T14:15:00.000Z` or Unix milliseconds, a value that reads as an
    /// integer taken as milliseconds. Defaults to an hour before now. Inclusive.
    pub from: Option<String>,
    /// A comma list of ids.
    pub keys: Option<String>,
    /// A comma list of decision kinds, `exhausted`, `held`, `moved`, `placed`, `refused`, `renewed`, the
    /// pseudo-kind `probe` for a keepalive probe's decision of any kind, and event kinds, the `kind` list of
    /// `GET /admin/requests/{id}`. Absent, the set is every decision and event kind. Present, it names exactly the
    /// kinds listed, so `kinds=probe` lists the probes alone, and an empty `kinds=` reads as absent.
    pub kinds: Option<String>,
    /// 1 to 200, default 25.
    pub limit: Option<u32>,
    /// A comma list of ids.
    pub models: Option<String>,
    /// A comma list of ids. Matches the decisions and the events that name the pool, so an event that names none is
    /// left out.
    pub pools: Option<String>,
    /// One request id: its decisions and the events that name it.
    pub request: Option<String>,
    /// A session id or its prefix, matched literally: `_` and `%` are characters.
    pub session: Option<String>,
    /// As `from`. Defaults to now. Inclusive.
    pub to: Option<String>,
}

/// Read a page of decisions and events.
#[utoipa::path(
    get,
    path = "/admin/routing-log",
    operation_id = "routing_log_list",
    tag = "Routing log",
    params(RoutingLogQuery),
    responses(
        (status = 200, description = "The page.", body = RoutingLog),
        (status = 400, description = concat!(
            "- `{name}: {message}`, the parser's message behind the key, for a query key outside the parameters\n",
            "- `unknown kind {name}`\n",
            "- `{name} is not a time`, for `from` or `to`\n",
            "- `limit is 1 to 200`\n",
            "- `cursor is <at>:<rank>:<id>`",
        ), body = ErrorBody, example = json!({"error": "limit is 1 to 200"})),
        (status = 500, response = LedgerFailure),
    ),
)]
pub(crate) async fn list(
    State(state): State<Arc<AdminState>>,
    AdminQuery(q): AdminQuery<RoutingLogQuery>,
) -> Response {
    let now = (state.clock)();
    let (from, to) = match (time(q.from.as_deref(), "from"), time(q.to.as_deref(), "to")) {
        (Ok(from), Ok(to)) => (from.unwrap_or(now - HOUR_MS), to.unwrap_or(now)),
        (Err(error), _) | (_, Err(error)) => return failure(StatusCode::BAD_REQUEST, &error),
    };
    // An emptied list reads as an absent one, every kind, as the emptied fields below read as absent.
    let kinds = match Some(list_param(q.kinds.as_deref()))
        .filter(|kinds| !kinds.is_empty())
        .map(|names| LogKinds::parse(&names))
        .transpose()
    {
        Ok(kinds) => kinds,
        Err(unknown) => {
            return failure(StatusCode::BAD_REQUEST, &format!("unknown kind {unknown}"))
        }
    };
    let limit = match q.limit.map(|n| n as usize) {
        None => DEFAULT_LIMIT,
        Some(n) if (1..=MAX_LIMIT).contains(&n) => n,
        Some(_) => return failure(StatusCode::BAD_REQUEST, "limit is 1 to 200"),
    };
    let dir = q.dir.unwrap_or_default();
    let cursor = match q.cursor.as_deref().map(RoutingLogCursor::parse) {
        None => None,
        Some(Some(cursor)) => Some(cursor),
        Some(None) => return failure(StatusCode::BAD_REQUEST, "cursor is <at>:<rank>:<id>"),
    };
    let filter = RoutingLogFilter {
        from,
        to,
        request: text_param(q.request.as_deref()),
        session: text_param(q.session.as_deref()),
        agent_id: text_param(q.agent_id.as_deref()),
        keys: list_param(q.keys.as_deref()),
        pools: list_param(q.pools.as_deref()),
        accounts: list_param(q.accounts.as_deref()),
        models: list_param(q.models.as_deref()),
        kinds,
    };
    let page = state
        .ledger
        .db()
        .read(move |c| list_routing_log(c, &filter, dir, cursor.as_ref(), limit))
        .await;
    let page = match page {
        Ok(page) => page,
        Err(e) => return ledger_failure(e),
    };
    Json(RoutingLog {
        rows: page.rows.into_iter().map(row_json).collect(),
        next_cursor: page.next_cursor,
        counts: page
            .counts
            .map(|(decisions, events)| Counts { decisions, events }),
    })
    .into_response()
}

fn row_json(row: RoutingLogRow) -> PageRow {
    match row {
        RoutingLogRow::Decision(d) => PageRow::Decision(decision_json(d)),
        RoutingLogRow::Event(e) => PageRow::Event(Box::new(event_json(e))),
    }
}

/// The summary repeats the `kind` and `probe` columns. The columns' values stand, so no field is answered twice.
fn decision_json(d: DecisionListRow) -> Value {
    let mut row = Map::new();
    row.insert("type".into(), "decision".into());
    let columns = json!({
        "request_id": d.request_id, "seq": d.seq, "attempt": d.attempt, "attempt_count": d.attempt_count,
        "at": d.at, "kind": d.kind, "probe": d.probe, "key_id": d.key_id, "pool_id": d.pool_id,
        "session_id": d.session_id, "agent_id": d.agent_id, "model": d.model, "account_id": d.account_id,
        "from_account_id": d.from_account_id,
    });
    if let Value::Object(columns) = columns {
        row.extend(columns);
    }
    if let Value::Object(summary) = d.summary {
        for (name, value) in summary {
            row.entry(name).or_insert(value);
        }
    }
    row.insert("cache".into(), json!(d.cache));
    row.insert("status".into(), json!(d.status));
    Value::Object(row)
}

fn event_json(e: EventListRow) -> EventRow {
    EventRow {
        kind_of_row: "event".into(),
        id: e.id,
        at: e.at,
        kind: e.kind,
        account_id: e.account_id,
        key_id: e.key_id,
        pool_id: e.pool_id,
        session_id: e.session_id,
        agent_id: e.agent_id,
        model: e.model,
        request_id: e.request_id,
        actor: e.actor,
        detail: e.detail,
    }
}

/// Read one decision's record.
#[utoipa::path(
    get,
    path = "/admin/requests/{id}/decisions/{seq}",
    operation_id = "request_decision",
    tag = "Requests",
    params(
        ("id" = String, Path, description = "The request's id"),
        ("seq" = String, Path, description = "The decision's sequence number, counted from 1"),
    ),
    responses(
        (status = 200, description = "The decision's record.", body = DecisionRecord),
        (status = 400, description = concat!(
            "`seq is the decision's sequence number`, ",
            "for a `seq` that is not a whole number",
        ), body = ErrorBody, example = json!({"error": "seq is the decision's sequence number"})),
        (status = 404, description = concat!(
            "`no decision {seq} for request {id}`, ",
            "for a decision the retention purged and one never written alike",
        ), body = ErrorBody, example = json!({"error": "no decision {seq} for request {id}"})),
        (status = 500, response = LedgerFailure),
    ),
)]
// Purged and never written answer the same 404: the row is the only witness either way. A `seq` that is no
// sequence number answers 400, since no decision could ever be written under it.
pub(crate) async fn record(
    State(state): State<Arc<AdminState>>,
    Path((id, seq)): Path<(String, String)>,
) -> Response {
    let missing = || {
        failure(
            StatusCode::NOT_FOUND,
            &format!("no decision {seq} for request {id}"),
        )
    };
    if seq.is_empty() || !seq.bytes().all(|b| b.is_ascii_digit()) {
        return failure(
            StatusCode::BAD_REQUEST,
            "seq is the decision's sequence number",
        );
    }
    // Past `u32` it is still a sequence number, one no request reaches.
    let Ok(n) = seq.parse::<u32>() else {
        return missing();
    };
    let request_id = id.clone();
    match state
        .ledger
        .db()
        .read(move |c| decision_record(c, &request_id, n))
        .await
    {
        Ok(Some(record)) => Json(record).into_response(),
        Ok(None) => missing(),
        Err(e) => ledger_failure(e),
    }
}
