//! Reads for the admin routes: the request log with its filters and cursor, the rollup series and breakdown
//! with merged histograms, the dashboard's day, and the newest quota sample per window.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, LazyLock};

use indexmap::IndexMap;
use phoebis_bus::Kind;
use phoebis_oauth::ClaimOutcome;
use phoebis_relay::EFFORT_LEVELS;
use phoebis_routing::{
    model_week, spend_reset_estimate, BurnUnit, MemberSpend, PinUsage, DAY_MS, FIVE_HOUR, HOUR_MS,
    MAIN_AGENT, REFRESHING_CLASSES, SEVEN_DAY, SEVEN_DAY_FABLE,
};
use phoebis_store::{canonical_id, AccountKind, AttachmentSubject, BudgetPeriod};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;
use serde_json::Value;

use crate::db::{
    event_select, fill_guardrails, iterations_of, newest_landing_stamp, on_one_snapshot, opt_u64,
    request_guardrails, row_to_event, row_to_extra_usage_sample, row_to_quota_sample,
    row_to_request, with_attempts, LedgerDb, REQUEST_SELECT,
};
use crate::histogram::Histogram;
use crate::pattern::{literal_like, Patterns, ESCAPE};
use crate::plan::{free_shares, funding_of, CostRevisions, Funding, PlanTables, WindowShares};
use crate::price::{price_equivalent_at, price_row, price_usd, AttemptFacts, Priced, RowKey};
use crate::pricing::{Band, PriceRevisions, PriceTable, Speed};
use crate::record::{
    AttemptRecord, EventRecord, ExtraUsageSampleRecord, IterationRecord, QuotaSampleRecord,
    RequestRecord,
};
use crate::rollup::{
    add_counts, deltas_of, detail_json, fold_client_of, fold_user_agent_of, hour_end, hour_of,
    last_millisecond, migration_reason, read_rollups, row_to_rollup_at, trailing_day_hours,
    visit_rollups, CostSplit, KeySelector, RollupRow, RollupSelect, RoutingKind,
    COLUMNS as ROLLUP_COLUMNS, DIMENSION_MAX_BYTES, EXPIRED_BETWEEN_TURNS,
    EXPIRED_BETWEEN_TURNS_UNRELEASED, HIT_SUFFIX, NO_CLASS, NO_EFFORT, NO_PLAN_PROBES,
    OTHER_DIMENSION, PAGE_HOURS, TRANSFORMATIONS_MOVED, TRANSFORMATIONS_NONE,
    TRANSFORMATIONS_REPORTED, TRANSFORMATIONS_REPORTED_FROM, UNATTRIBUTED,
};
use crate::session_totals::{
    fill_ended, Serving, SessionRequest, FACTS_COLUMNS as SESSION_FACTS_COLUMNS, RESERVED_ID,
    SUMS_COLUMNS as SESSION_SUMS_COLUMNS,
};
use crate::LedgerError;

pub fn parse_range(range: Option<&str>, now: i64) -> Result<(i64, i64), String> {
    match range.unwrap_or("24h") {
        "1h" => Ok((now - HOUR_MS, now)),
        "24h" => Ok((now - DAY_MS, now)),
        "7d" => Ok((now - 7 * DAY_MS, now)),
        "30d" => Ok((now - 30 * DAY_MS, now)),
        custom => {
            let (from, to) = custom.split_once(',').ok_or_else(|| {
                "range is 1h, 24h, 7d, 30d, or <from>,<to> in Unix milliseconds".to_string()
            })?;
            let (from, to) = (
                from.trim()
                    .parse::<i64>()
                    .map_err(|_| "from is not a number".to_string())?,
                to.trim()
                    .parse::<i64>()
                    .map_err(|_| "to is not a number".to_string())?,
            );
            if from >= to {
                return Err("from must be before to".into());
            }
            if to > now + DAY_MS {
                return Err("to is past the ledger's lifetime".into());
            }
            // Saturating: a `from` near `i64::MIN` would overflow the subtraction, and the span it names is
            // refused here either way.
            if to.saturating_sub(from) > MAX_RANGE_MS {
                return Err("a custom range spans at most 400 days".into());
            }
            Ok((from, to))
        }
    }
}

/// The widest custom range, 400 days, which outlasts the rollups' 365-day default retention: under the default a
/// wider one reads nothing more and would only size the chart.
pub const MAX_RANGE_MS: i64 = 400 * DAY_MS;

/// The most points one series or traffic answer may carry; every allowed range at its bucket size stays
/// under this, so the check is a guard against arithmetic, not a limit a caller meets.
pub const MAX_POINTS: i64 = 10_000;

/// The first hour boundary at or after `at_ms`, in seconds: the exclusive upper bound of a range in hours.
pub fn hour_ceil(at_ms: i64) -> i64 {
    let floor = hour_of(at_ms);
    if floor * 1_000 == at_ms {
        floor
    } else {
        hour_end(floor)
    }
}

/// Coarser buckets for longer ranges, so a 30-day chart is a few hundred points rather than seven hundred
/// hourly ones per group.
pub fn bucket_seconds(from: i64, to: i64) -> i64 {
    let span = to - from;
    if span <= 48 * HOUR_MS {
        3_600
    } else if span <= 30 * DAY_MS {
        21_600
    } else {
        86_400
    }
}

/// A request with its attempts, in attempt order.
pub type RequestWithAttempts = (RequestRecord, Vec<AttemptRecord>);

#[derive(Clone, Debug, Default)]
pub struct RequestFilter {
    pub text: Option<String>,
    /// Keep the one request whose id equals the value, literally.
    pub request: Option<String>,
    /// Keep the requests whose session id equals the value, literally.
    pub session: Option<String>,
    /// Keep the requests whose `agent_id` equals the value, literally.
    pub agent_id: Option<String>,
    /// Keep the rows whose `landed_at` is above the value.
    pub landed_after: Option<i64>,
    pub keys: Vec<String>,
    pub pools: Vec<String>,
    /// Keep the requests whose serving attempt, the last one, ran on an account in the list: the account the
    /// rollups file a request under. `UNATTRIBUTED` keeps a request no attempt served.
    pub accounts: Vec<String>,
    pub models: Vec<String>,
    pub kinds: Vec<String>,
    pub statuses: Vec<u16>,
    pub outcomes: Vec<String>,
    /// A pattern under the wildcard grammar of `crate::pattern`; a value with no wildcard matches in full.
    pub user_agent: Patterns,
    /// A pattern under the wildcard grammar over the row's `client`; a row with none matches `-`.
    pub client: Patterns,
    /// Patterns under the wildcard grammar over the row's `client` folded as the rollup folds it, as the series read
    /// them: a row matches when any pattern matches. Read by `refusal_categories`, the request log reading the
    /// singular `client`.
    pub clients: Patterns,
    /// Patterns under the wildcard grammar over the agent's first product token, as the series read them: a row
    /// matches when any pattern matches. Read by `refusal_categories`, the request log reading the singular
    /// `user_agent` raw.
    pub user_agents: Patterns,
    pub agent_types: Vec<String>,
    pub turn_origins: Vec<String>,
    /// `fast`, `standard`: the serving attempt's `speed`, else `fast` for a request that asked for it and
    /// `standard` otherwise.
    pub speeds: Vec<String>,
    /// Keep the requests that waited through a hold (`held` on the request row).
    pub held: bool,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub include_probes: bool,
    /// Keep the requests whose serving attempt, the last one, reads a reason in the list. A request with no
    /// attempt or a null serving reason never matches. Any name, as the route passes any name the beta sent.
    pub cache_miss_reasons: Vec<String>,
    /// Keep the requests whose serving attempt's answer dropped a block under a `<type>.<reason>` key in the list. A
    /// request whose answer listed nothing, or carried no such member, never matches.
    pub input_transformations: Vec<String>,
    /// Keep the requests whose effort, folded as the rollups fold it (`none` for none, `other` past the six),
    /// is in the list.
    pub efforts: Vec<String>,
    /// Keep the requests whose class, folded as the rollups fold it (`-` for none, `other` outside the
    /// identifier charset or past the bound), is in the list.
    pub request_classes: Vec<String>,
    /// Keep the requests whose classifier standing, `client`, `client_off` or `-` for none, is in the list.
    pub classifiers: Vec<String>,
    /// Keep the requests a listed guardrail matched, `-` the requests no guardrail matched.
    pub guardrails: Vec<String>,
    /// Keep the requests whose serving attempt, the last one, answered a stop reason in the list, `-` a request whose
    /// serving attempt carries none or that no attempt served.
    pub stop_reasons: Vec<String>,
    /// Keep the requests whose serving attempt answered a refusal category in the list, `-` as for `stop_reasons`.
    pub refusal_categories: Vec<String>,
    /// Keep the requests whose row carries a fallback credit's digest (`true`) or carries none (`false`).
    pub fallback: Option<bool>,
    /// The range's `to` is fixed, so `landed_through` may pass it: a row received before `to` lands after it, and a
    /// poll over a fixed range reads it once. False for a live range, whose `to` moves with the clock.
    pub fixed_end: bool,
}

pub(crate) fn in_list<T: Clone + Into<rusqlite::types::Value>>(
    column: &str,
    values: &[T],
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    if values.is_empty() {
        return;
    }
    let marks = bind_all(values, args);
    clauses.push(format!("{column} IN ({marks})"));
}

/// The inclusive `received_at` range, `from` bound ahead of `to`.
fn received_range(
    from: Option<i64>,
    to: Option<i64>,
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    if let Some(from) = from {
        args.push(from.into());
        clauses.push(format!("received_at >= ?{}", args.len()));
    }
    if let Some(to) = to {
        args.push(to.into());
        clauses.push(format!("received_at <= ?{}", args.len()));
    }
}

/// The `WHERE` of `clauses` joined under `AND`, empty for no clause.
fn where_of(clauses: &[String]) -> String {
    if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    }
}

/// A model filter as the ledger's reads match it, each model folded through `canonical_id`.
fn canonical_models(models: &[String]) -> Vec<String> {
    models.iter().map(|m| canonical_id(m)).collect()
}

/// The pool term of a rollups read. The member index leads with the pool, so a pool bound alone would have the
/// planner walk the pool's whole retention before the hour filter: the unary plus keeps that term off the index, as
/// `top_sessions_statement` keeps its accounts off theirs, and a pool with an account bound keeps the member index's
/// full prefix.
pub(crate) fn pool_term(
    pools: &[String],
    accounts: &[String],
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    let column = if accounts.is_empty() {
        "+pool_id"
    } else {
        "pool_id"
    };
    in_list(column, pools, args, clauses);
}

pub(crate) fn bind_all<T: Clone + Into<rusqlite::types::Value>>(
    values: &[T],
    args: &mut Vec<rusqlite::types::Value>,
) -> String {
    values
        .iter()
        .map(|v| {
            args.push(v.clone().into());
            format!("?{}", args.len())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// `values` as the quoted literals of a SQL list, for an `IN` over a set the code names.
fn sql_list(values: &[&str]) -> String {
    values
        .iter()
        .map(|v| format!("'{v}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `column` folded as `fold_effort` folds a request's effort, in SQL.
pub(crate) fn effort_fold_sql(column: &str) -> String {
    let levels: Vec<&str> = EFFORT_LEVELS.into_iter().chain([NO_EFFORT]).collect();
    let levels = sql_list(&levels);
    format!("CASE WHEN {column} IS NULL THEN '{NO_EFFORT}' WHEN {column} IN ({levels}) THEN {column} ELSE '{OTHER_DIMENSION}' END")
}

/// `column` folded as `fold_identifier` folds a request's class, in SQL, `NO_CLASS` for NULL.
pub(crate) fn class_fold_sql(column: &str) -> String {
    // The charset is `identifier_byte`'s. The GLOB keeps the value to ASCII, so SQLite's character length is its
    // byte length and the bound reads as the rollups' `DIMENSION_MAX_BYTES`.
    format!(
        "CASE WHEN {column} IS NULL THEN '{NO_CLASS}' WHEN length({column}) BETWEEN 1 AND {DIMENSION_MAX_BYTES} \
         AND {column} NOT GLOB '*[^A-Za-z0-9./:_-]*' THEN {column} ELSE '{OTHER_DIMENSION}' END"
    )
}

/// `key_id` and `pool_id` are NULL where the rollups say `-`, so a drill-down from the unattributed analytics
/// row must reach the NULL the reserved id stands for.
fn in_list_or_null(
    column: &str,
    values: &[String],
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    if !values.iter().any(|v| v == UNATTRIBUTED) {
        return in_list(column, values, args, clauses);
    }
    let marks = bind_all(values, args);
    clauses.push(format!("({column} IN ({marks}) OR {column} IS NULL)"));
}

/// The request log reads a `keys` selector as the analytics do: a bare id is the live generation,
/// `<id>@<generation>` that one, and the reserved id reaches the NULL it stands for. A bare id no live key holds
/// selects nothing, as `LiveKeys::selects` answers it, so a filter made of such ids answers no row.
fn key_lifetimes(
    selectors: &[String],
    live: &LiveKeys,
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    match key_selectors(selectors, live) {
        Some(keys) => key_clause(&keys, true, args, clauses),
        None => clauses.push("0".into()),
    }
}

/// Each selector as `LiveKeys::selects` reads it: the reserved id at any generation, every other selector at the
/// lifetime `lifetime_of` answers. A selector that names no lifetime drops out, and `None` where `selectors` names keys
/// and every one drops out, which selects no row rather than every row.
fn key_selectors(selectors: &[String], live: &LiveKeys) -> Option<Vec<KeySelector>> {
    let keys: Vec<KeySelector> = selectors
        .iter()
        .filter_map(|selector| {
            if selector == UNATTRIBUTED {
                return Some(KeySelector {
                    key_id: UNATTRIBUTED.into(),
                    key_generation: None,
                });
            }
            live.lifetime_of(selector)
                .map(|(id, generation)| KeySelector {
                    key_id: id.into(),
                    key_generation: Some(generation),
                })
        })
        .collect();
    (selectors.is_empty() || !keys.is_empty()).then_some(keys)
}

/// One clause matching any of `keys`, a selector with a generation on the pair and one without on the id alone. With
/// `reserved_is_null` a selector without a generation also reaches the NULL `key_id` the requests table stores for
/// the reserved id, where the rollups store the id itself. No clause when `keys` is empty.
pub(crate) fn key_clause(
    keys: &[KeySelector],
    reserved_is_null: bool,
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    if keys.is_empty() {
        return;
    }
    let parts: Vec<String> = keys
        .iter()
        .map(|k| {
            args.push(k.key_id.clone().into());
            let at_id = args.len();
            match k.key_generation {
                Some(generation) => {
                    args.push(generation.into());
                    format!("(key_id = ?{at_id} AND key_generation = ?{})", at_id + 1)
                }
                None if reserved_is_null => format!("key_id = ?{at_id} OR key_id IS NULL"),
                None => format!("key_id = ?{at_id}"),
            }
        })
        .collect();
    clauses.push(format!("({})", any_of(parts)));
}

/// `terms` joined by `OR` in pairs, each pair in parentheses, to a tree whose depth grows with the logarithm of the
/// count. SQLite bounds the depth of an expression, and a chain of `OR` is as deep as its count of terms.
fn any_of(mut terms: Vec<String>) -> String {
    while terms.len() > 1 {
        terms = terms
            .chunks(2)
            .map(|pair| format!("({})", pair.join(" OR ")))
            .collect();
    }
    terms.pop().unwrap_or_default()
}

/// One clause matching any of `patterns` against `column` under the wildcard grammar of `crate::pattern`;
/// `column` reads as `-` where it is NULL, as the rollup fold already does. No clause when `patterns` is empty.
pub(crate) fn pattern_any(
    column: &str,
    patterns: &[String],
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    if patterns.is_empty() {
        return;
    }
    let parts: Vec<String> = patterns
        .iter()
        .map(|p| {
            args.push(crate::pattern::to_like(p).into());
            format!(
                "COALESCE({column}, '-') LIKE ?{} ESCAPE '{ESCAPE}'",
                args.len()
            )
        })
        .collect();
    clauses.push(format!("({})", parts.join(" OR ")));
}

/// The `WHERE` clauses `filter` sets on the requests table with the values they bind, numbered in the order bound.
/// The key filter reads the selectors the analytics do, against the row's `(key_id, key_generation)`, and `live` says
/// which generation a bare id names.
fn filter_clauses(
    filter: &RequestFilter,
    live: &LiveKeys,
) -> (Vec<rusqlite::types::Value>, Vec<String>) {
    let mut args: Vec<rusqlite::types::Value> = Vec::new();
    let mut clauses: Vec<String> = Vec::new();
    if let Some(text) = filter.text.as_deref() {
        args.push(format!("%{}%", literal_like(text)).into());
        let n = args.len();
        clauses.push(format!("(id LIKE ?{n} ESCAPE '{ESCAPE}' OR session_id LIKE ?{n} ESCAPE '{ESCAPE}' OR key_id LIKE ?{n} ESCAPE '{ESCAPE}' OR model LIKE ?{n} ESCAPE '{ESCAPE}' OR error_code LIKE ?{n} ESCAPE '{ESCAPE}' OR EXISTS (SELECT 1 FROM attempts a WHERE a.request_id = requests.id AND (a.account_id LIKE ?{n} ESCAPE '{ESCAPE}' OR a.upstream_request_id LIKE ?{n} ESCAPE '{ESCAPE}' OR a.upstream_message_id LIKE ?{n} ESCAPE '{ESCAPE}')))"));
    }
    if let Some(request) = filter.request.as_deref() {
        args.push(request.to_string().into());
        clauses.push(format!("id = ?{}", args.len()));
    }
    if let Some(session) = filter.session.as_deref() {
        args.push(session.to_string().into());
        clauses.push(format!("session_id = ?{}", args.len()));
    }
    if let Some(agent_id) = filter.agent_id.as_deref() {
        args.push(agent_id.to_string().into());
        clauses.push(format!("agent_id = ?{}", args.len()));
    }
    if let Some(landed_after) = filter.landed_after {
        args.push(landed_after.into());
        clauses.push(format!("landed_at > ?{}", args.len()));
    }
    key_lifetimes(&filter.keys, live, &mut args, &mut clauses);
    in_list_or_null("pool_id", &filter.pools, &mut args, &mut clauses);
    in_list(
        "canonical_model",
        &canonical_models(&filter.models),
        &mut args,
        &mut clauses,
    );
    in_list("kind", &filter.kinds, &mut args, &mut clauses);
    in_list("outcome", &filter.outcomes, &mut args, &mut clauses);
    in_list("status", &filter.statuses, &mut args, &mut clauses);
    // The column holds the serving attempt's account written at the landing: the last attempt, the account the rollups
    // file a request under, so a request that failed over lists under the account that answered it. A request no
    // attempt served reads as the reserved id.
    in_list(
        &format!("COALESCE(requests.serving_account_id, '{UNATTRIBUTED}')"),
        &filter.accounts,
        &mut args,
        &mut clauses,
    );
    // The column holds the serving attempt's speed written at the landing under the rollups' fold. A request no
    // attempt served files under the speed it asked for.
    in_list(
        "COALESCE(requests.speed, CASE WHEN requests.requested_speed = 'fast' THEN 'fast' ELSE 'standard' END)",
        &filter.speeds,
        &mut args,
        &mut clauses,
    );
    // The column holds the serving attempt's reason written at the landing, the one the rollups count a request's
    // reason on. A request with no attempt or a null serving reason matches nothing.
    in_list(
        "requests.cache_miss_reason",
        &filter.cache_miss_reasons,
        &mut args,
        &mut clauses,
    );
    // The column holds the serving attempt's dropped blocks written at the landing. A listed key matches a key of the
    // object whole, never a part of the column's text, and a null or an empty object matches no key.
    if !filter.input_transformations.is_empty() {
        let marks = bind_all(&filter.input_transformations, &mut args);
        clauses.push(format!(
            "EXISTS (SELECT 1 FROM json_each(requests.input_transformations) WHERE key IN ({marks}))"
        ));
    }
    // The two columns hold the serving attempt's words written at the landing. A NULL matches no list, so a serving
    // attempt that names no word, or a request no attempt served, reads as `-`.
    in_list(
        "COALESCE(requests.stop_reason, '-')",
        &filter.stop_reasons,
        &mut args,
        &mut clauses,
    );
    in_list(
        "COALESCE(requests.refusal_category, '-')",
        &filter.refusal_categories,
        &mut args,
        &mut clauses,
    );
    in_list(
        &effort_fold_sql("requests.effort"),
        &filter.efforts,
        &mut args,
        &mut clauses,
    );
    in_list(
        &class_fold_sql("requests.request_class"),
        &filter.request_classes,
        &mut args,
        &mut clauses,
    );
    in_list(
        &class_fold_sql("requests.classifier"),
        &filter.classifiers,
        &mut args,
        &mut clauses,
    );
    if filter.held {
        clauses.push("requests.held IS NOT NULL".into());
    }
    match filter.fallback {
        Some(true) => clauses.push("requests.fallback_digest IS NOT NULL".into()),
        Some(false) => clauses.push("requests.fallback_digest IS NULL".into()),
        None => {}
    }
    // The rollups and the console's fold already read an absent agent or client as `-`; `pattern_any`'s
    // coalesce keeps a nullable column from excluding such a row from both the wildcard and the exact marker.
    pattern_any("user_agent", &filter.user_agent, &mut args, &mut clauses);
    pattern_any("client", &filter.client, &mut args, &mut clauses);
    in_list("agent_type", &filter.agent_types, &mut args, &mut clauses);
    in_list("turn_origin", &filter.turn_origins, &mut args, &mut clauses);
    if !filter.guardrails.is_empty() {
        let ids: Vec<String> = filter
            .guardrails
            .iter()
            .filter(|g| *g != "-")
            .cloned()
            .collect();
        let mut either = Vec::new();
        // The child table's primary key leads with the request, so each lookup is a seek per row while the outer
        // walk keeps its own index.
        if !ids.is_empty() {
            let marks = bind_all(&ids, &mut args);
            either.push(format!(
                "EXISTS (SELECT 1 FROM request_guardrails g WHERE g.request_id = requests.id AND g.guardrail_id IN ({marks}))"
            ));
        }
        if filter.guardrails.iter().any(|g| g == "-") {
            either.push(
                "NOT EXISTS (SELECT 1 FROM request_guardrails g WHERE g.request_id = requests.id)"
                    .to_string(),
            );
        }
        clauses.push(format!("({})", either.join(" OR ")));
    }
    if !filter.include_probes && !filter.kinds.iter().any(|k| k == Kind::Probe.as_str()) {
        clauses.push("kind != 'probe'".into());
    }
    received_range(filter.from, filter.to, &mut args, &mut clauses);
    (args, clauses)
}

phoebis_store::text_enum! {
    plain deserialize
    /// The request list's order keys, each word the requests table's column it orders by. `ReceivedAt` is the default
    /// and the only key with an index, so the others sort the rows the filters admit. A row without the figure of a
    /// nullable key sorts after every row with it, under either direction.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum RequestOrder {
        #[default]
        ReceivedAt => "received_at",
        Attempts => "attempts",
        DurationMs => "duration_ms",
        TtfbMs => "ttfb_ms",
        InputTokens => "input_tokens",
        OutputTokens => "output_tokens",
    }
}

impl RequestOrder {
    /// Whether the key's column can be null. The null prefix joins the order and the cursor on such a key alone, so
    /// `received_at` keeps its walk of `requests_received` (its id tie-break sorted), and `attempts`, which has no
    /// index, keeps the same shape as the other not-null key.
    fn nullable(self) -> bool {
        match self {
            RequestOrder::ReceivedAt | RequestOrder::Attempts => false,
            RequestOrder::DurationMs
            | RequestOrder::TtfbMs
            | RequestOrder::InputTokens
            | RequestOrder::OutputTokens => true,
        }
    }

    /// The key's figure on a listed row, the value its cursor carries.
    fn value_of(self, r: &RequestRecord) -> Option<i64> {
        match self {
            RequestOrder::ReceivedAt => Some(r.received_at),
            RequestOrder::Attempts => Some(i64::from(r.attempts)),
            RequestOrder::DurationMs => r.duration_ms,
            RequestOrder::TtfbMs => r.ttfb_ms,
            RequestOrder::InputTokens => r.serving.input_tokens.map(|n| n as i64),
            RequestOrder::OutputTokens => r.serving.output_tokens.map(|n| n as i64),
        }
    }
}

phoebis_store::text_enum! {
    plain deserialize
    /// `desc` (the default) or `asc`, the direction of a paged read's order.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Direction {
        #[default]
        Desc => "desc",
        Asc => "asc",
    }
}

impl Direction {
    fn sql(self) -> &'static str {
        match self {
            Direction::Desc => "DESC",
            Direction::Asc => "ASC",
        }
    }

    /// The comparison a row past the cursor's value meets.
    fn past(self) -> &'static str {
        match self {
            Direction::Desc => "<",
            Direction::Asc => ">",
        }
    }

    /// The comparison on `at` alone that a routing log row of `own_rank` past a cursor of the other list's
    /// `cursor_rank` meets. The log orders by `(at, rank)` in this direction, a decision ranking 1 and an event 0, so
    /// newest first the decisions come before the events at one `at` and oldest first after them. A row whose rank
    /// sorts after the cursor's is past it at the cursor's own `at` too.
    fn past_across(self, own_rank: u8, cursor_rank: u8) -> &'static str {
        match self {
            Direction::Desc if own_rank < cursor_rank => "<=",
            Direction::Asc if own_rank > cursor_rank => ">=",
            _ => self.past(),
        }
    }
}

/// The request list's statement and its binds, spelled once so the seeded plan test explains the statement the
/// read runs under each filter.
fn list_requests_statement(
    filter: &RequestFilter,
    live: &LiveKeys,
    order: RequestOrder,
    dir: Direction,
    cursor: Option<&RequestCursor>,
    limit: usize,
) -> (String, Vec<rusqlite::types::Value>) {
    let (mut args, mut clauses) = filter_clauses(filter, live);
    let column = order.as_str();
    let past = dir.past();
    if let Some(cursor) = cursor {
        let n = args.len() + 1;
        let clause = match cursor.value {
            // Past a row without the figure lie only the rows without it, past its id.
            None if order.nullable() => {
                args.push(cursor.id.clone().into());
                format!("({column} IS NULL AND id {past} ?{n})")
            }
            value => {
                args.push(value.into());
                args.push(cursor.id.clone().into());
                let pair = format!(
                    "{column} {past} ?{n} OR ({column} = ?{n} AND id {past} ?{})",
                    n + 1
                );
                if order.nullable() {
                    format!("({column} IS NULL OR {pair})")
                } else {
                    format!("({pair})")
                }
            }
        };
        clauses.push(clause);
    }
    let r#where = where_of(&clauses);
    // Few rows lie past a poll's stamp, which the planner cannot tell: left to itself it reads each request that arrived
    // in the poll's range.
    let index = if filter.landed_after.is_some() {
        " INDEXED BY requests_landed_at"
    } else {
        ""
    };
    // `IS NULL` reads 0 for a figure and 1 for none, so the rows without the figure sort last under either direction.
    let nulls_last = if order.nullable() {
        format!("{column} IS NULL, ")
    } else {
        String::new()
    };
    let dir = dir.sql();
    // One row past the page says whether a next page exists, so a page of exactly `limit` rows offers no
    // cursor that would only lead to an empty page.
    args.push(((limit + 1) as i64).into());
    let order_by = format!("ORDER BY {nulls_last}{column} {dir}, id {dir}");
    let limit_at = args.len();
    let sql = if order == RequestOrder::ReceivedAt {
        format!("{REQUEST_SELECT}{index}{where} {order_by} LIMIT ?{limit_at}")
    } else {
        // A key with no index sorts every admitted row, so the sort ranks the ids alone and the page reads its rows by
        // primary key, rather than loading each candidate's whole row into the sorter.
        format!(
            "{REQUEST_SELECT} WHERE id IN (SELECT id FROM requests{index}{where} {order_by} LIMIT ?{limit_at}) {order_by}"
        )
    };
    (sql, args)
}

/// The request log's page under `filter` in `order` and `dir`, from `cursor` on: by default newest first, the
/// newest `received_at` and then the highest id.
pub fn list_requests(
    conn: &Connection,
    filter: &RequestFilter,
    live: &LiveKeys,
    order: RequestOrder,
    dir: Direction,
    cursor: Option<&RequestCursor>,
    limit: usize,
) -> Result<(Vec<RequestWithAttempts>, Option<String>), LedgerError> {
    let (sql, args) = list_requests_statement(filter, live, order, dir, cursor, limit);
    let mut stmt = conn.prepare(&sql)?;
    let mut requests = stmt
        .query_map(params_from_iter(args), row_to_request)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = next_page(&mut requests, limit, |r| {
        RequestCursor::of(&r.id, order.value_of(r)).encode()
    });
    let mut out = with_attempts(conn, requests)?;
    fill_guardrails(conn, &mut out)?;
    Ok((out, next))
}

/// Truncates `rows`, read one row past `limit`, to the page, and answers the cursor of the page's last row while a row
/// lay beyond it, so a page of exactly `limit` rows offers no cursor that would only lead to an empty page.
fn next_page<T, C>(rows: &mut Vec<T>, limit: usize, cursor_of: impl FnOnce(&T) -> C) -> Option<C> {
    let more = rows.len() > limit;
    rows.truncate(limit);
    rows.last().filter(|_| more).map(cursor_of)
}

/// One page of `list_request_page`.
#[derive(Clone, Debug)]
pub struct RequestPage {
    pub rows: Vec<RequestWithAttempts>,
    /// The cursor past the page's last row, set only while a row lies beyond it.
    pub next: Option<String>,
    /// The newest `landed_at` the ledger holds at this read, whatever the page's filters admit, or `landed_after` where
    /// that is larger, and 0 where neither exists, capped at `to` where the read names one and `fixed_end` is false,
    /// read in the page's transaction.
    pub landed_through: i64,
}

/// `list_requests` with the ledger's newest write instant. Both reads share one transaction, so every row written after
/// this read carries a stamp above `landed_through`, and a poll that passes it back as `landed_after` under the same
/// filters misses no row.
pub fn list_request_page(
    conn: &Connection,
    filter: &RequestFilter,
    live: &LiveKeys,
    order: RequestOrder,
    dir: Direction,
    cursor: Option<&RequestCursor>,
    limit: usize,
) -> Result<RequestPage, LedgerError> {
    on_one_snapshot(conn, |conn| {
        let (rows, next) = list_requests(conn, filter, live, order, dir, cursor, limit)?;
        // The ledger's newest stamp loses the next poll no row: each later row stamps above it, and the rows that it
        // skips are rows that the same filters refused. A live range, whose `to` moves with the clock, needs the cap at
        // `to` as well, since the next poll's later bound admits a row that was received after this `to` and written
        // before this read. The writer stamps no row below its receipt, so that row stamps above `to` whatever the clock
        // reads, and the cap keeps the watermark below it. Under `fixed_end` the cap is off: the range's `to` is fixed,
        // so a row received before it and landed after it is read once by the poll that passes the stamp back.
        let landed_through = newest_landing_stamp(conn)?.max(filter.landed_after.unwrap_or(0));
        let landed_through = if filter.fixed_end {
            landed_through
        } else {
            filter
                .to
                .map_or(landed_through, |to| landed_through.min(to))
        };
        Ok(RequestPage {
            rows,
            next,
            landed_through,
        })
    })
}

/// The feature call list's filters, each list empty for no filter and each end of the range inclusive, as the request
/// list's are.
#[derive(Clone, Debug, Default)]
pub struct FeatureCallFilter {
    pub accounts: Vec<String>,
    pub features: Vec<String>,
    pub from: Option<i64>,
    pub keys: Vec<String>,
    pub outcomes: Vec<String>,
    pub to: Option<i64>,
}

/// One row of `feature_calls`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeatureCallRow {
    pub account_id: String,
    pub duration_ms: i64,
    pub error_code: Option<String>,
    pub feature: String,
    pub id: String,
    pub key_id: String,
    pub method: String,
    pub outcome: String,
    pub path: String,
    pub received_at: i64,
    pub status: Option<i64>,
}

/// The feature calls under `filter`, newest first by `received_at` and then by id, from `cursor` on, a cursor in
/// `list_requests`'s spelling under `RequestOrder::ReceivedAt`. The second value is the cursor past the page's last
/// row, set only while a row lies beyond it.
pub fn list_feature_calls(
    conn: &Connection,
    filter: &FeatureCallFilter,
    cursor: Option<&RequestCursor>,
    limit: usize,
) -> Result<(Vec<FeatureCallRow>, Option<String>), LedgerError> {
    let mut args = Vec::new();
    let mut clauses = Vec::new();
    in_list("account_id", &filter.accounts, &mut args, &mut clauses);
    in_list("feature", &filter.features, &mut args, &mut clauses);
    in_list("key_id", &filter.keys, &mut args, &mut clauses);
    in_list("outcome", &filter.outcomes, &mut args, &mut clauses);
    received_range(filter.from, filter.to, &mut args, &mut clauses);
    if let Some(cursor) = cursor {
        args.push(cursor.value.into());
        let n = args.len();
        args.push(cursor.id.clone().into());
        clauses.push(format!(
            "(received_at < ?{n} OR (received_at = ?{n} AND id < ?{}))",
            n + 1
        ));
    }
    let r#where = where_of(&clauses);
    // One row past the page says whether a next page exists.
    args.push(((limit + 1) as i64).into());
    let sql = format!(
        "SELECT account_id, duration_ms, error_code, feature, id, key_id, method, outcome, path, received_at, status \
         FROM feature_calls{where} ORDER BY received_at DESC, id DESC LIMIT ?{}",
        args.len()
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt
        .query_map(params_from_iter(args), |r| {
            Ok(FeatureCallRow {
                account_id: r.get(0)?,
                duration_ms: r.get(1)?,
                error_code: r.get(2)?,
                feature: r.get(3)?,
                id: r.get(4)?,
                key_id: r.get(5)?,
                method: r.get(6)?,
                outcome: r.get(7)?,
                path: r.get(8)?,
                received_at: r.get(9)?,
                status: r.get(10)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = next_page(&mut rows, limit, |row| {
        RequestCursor::of(&row.id, Some(row.received_at)).encode()
    });
    Ok((rows, next))
}

/// One refusal row: the request's canonical model, the category (`-` for none) and the refused requests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalCount {
    pub model: String,
    pub category: String,
    pub requests: u64,
}

/// The refusals in range by model and category, and the requests in range whose row carries a fallback digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusals {
    pub rows: Vec<RefusalCount>,
    pub fallbacks: u64,
}

/// The requests under `filter` in the whole hours the range from `from` to `to` touches, from the start of the hour
/// that holds `from` up to and not at the hour ceiling of `to`, whose serving attempt's `stop_reason` is `refusal`,
/// counted per model and category (`-` for a refusal with none), the largest count first and then the model and the
/// category, and the requests in the same hours and filter whose row carries a fallback credit's digest. Both read off
/// the request row's columns, the serving attempt's facts and the digest the request presented, written at the
/// landing, since no rollup carries the category or the digest. The `clients` and `user_agents` patterns match each
/// row's client and agent folded as the rollups fold them, so both figures narrow as the series do.
pub fn refusal_categories(
    conn: &Connection,
    filter: &RequestFilter,
    live: &LiveKeys,
    from: i64,
    to: i64,
) -> Result<Refusals, LedgerError> {
    let (start, end) = request_bounds(from, to);
    let filter = RequestFilter {
        from: Some(start),
        // `received_at` holds whole milliseconds, so `<=` one short of `end` reads the same rows as `< end`.
        to: Some(end - 1),
        ..filter.clone()
    };
    let (args, mut clauses) = filter_clauses(&filter, live);
    clauses
        .push("(requests.stop_reason = 'refusal' OR requests.fallback_digest IS NOT NULL)".into());
    // SQL does not express the fold, so the patterns match each raw pair in memory, grouped first so a pair repeated
    // across many refusals folds once per model and category.
    let sql = format!(
        "SELECT canonical_model, COALESCE(requests.refusal_category, '-') AS category, client, user_agent, \
         COUNT(CASE WHEN requests.stop_reason = 'refusal' THEN 1 END), COUNT(requests.fallback_digest) \
         FROM requests WHERE {} GROUP BY canonical_model, category, client, user_agent",
        clauses.join(" AND ")
    );
    let mut stmt = conn.prepare(&sql)?;
    let groups = stmt.query_map(params_from_iter(args), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, i64>(4)? as u64,
            r.get::<_, i64>(5)? as u64,
        ))
    })?;
    let mut counts: BTreeMap<(String, String), u64> = BTreeMap::new();
    let mut fallbacks = 0;
    for group in groups {
        let (model, category, client, user_agent, refused, presented) = group?;
        if !passes_request_patterns(
            &filter.clients,
            &filter.user_agents,
            client.as_deref(),
            user_agent.as_deref(),
        ) {
            continue;
        }
        if refused > 0 {
            *counts.entry((model, category)).or_default() += refused;
        }
        fallbacks += presented;
    }
    let mut rows: Vec<RefusalCount> = counts
        .into_iter()
        .map(|((model, category), requests)| RefusalCount {
            model,
            category,
            requests,
        })
        .collect();
    // The map hands the pairs in byte order, the model first, as SQLite compares text, and the stable sort keeps that
    // order among equal counts.
    rows.sort_by_key(|row| std::cmp::Reverse(row.requests));
    Ok(Refusals { rows, fallbacks })
}

/// Whether a request row passes the `clients` and `user_agents` patterns, each value folded as `deltas_of` keys the
/// hour row (`-` for none, the agent to its first product token), so a pattern reads as `passes_patterns` reads it.
fn passes_request_patterns(
    clients: &[String],
    user_agents: &[String],
    client: Option<&str>,
    user_agent: Option<&str>,
) -> bool {
    let passes = |patterns: &[String], raw: Option<&str>, fold: fn(Option<&str>) -> String| {
        if patterns.is_empty() {
            return true;
        }
        let value = fold(raw);
        patterns.iter().any(|p| crate::pattern::matches(p, &value))
    };
    passes(user_agents, user_agent, fold_user_agent_of) && passes(clients, client, fold_client_of)
}

/// The same three queries `LedgerDb::request` runs, over a connection the caller already holds.
pub fn request_by_id(
    conn: &Connection,
    id: &str,
) -> Result<Option<RequestWithAttempts>, LedgerError> {
    static STATEMENT: LazyLock<String> =
        LazyLock::new(|| format!("{REQUEST_SELECT} WHERE id = ?1"));
    on_one_snapshot(conn, |conn| {
        let row = conn
            .prepare_cached(&STATEMENT)?
            .query_row(params![id], row_to_request)
            .optional()?;
        let Some(request) = row else {
            return Ok(None);
        };
        let (mut request, attempts) = with_attempts(conn, vec![request])?
            .pop()
            .expect("with_attempts answers one row per request");
        request.guardrails = request_guardrails(conn, id)?;
        Ok(Some((request, attempts)))
    })
}

/// One guardrail's matches over a range: the ones that let the request through, the ones that blocked it, and the
/// blocked requests' bytes.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GuardrailCountRow {
    pub guardrail_id: String,
    pub observed: u64,
    pub blocked: u64,
    pub blocked_bytes: u64,
}

/// The two statements `guardrail_counts` prepares, spelled once so the plan test reads the statements the read runs.
const GUARDRAIL_COUNTS_SQL: &str = "SELECT guardrail_id, SUM(blocked = 0), SUM(blocked = 1) FROM request_guardrails WHERE received_at >= ?1 AND received_at < ?2 GROUP BY guardrail_id ORDER BY guardrail_id";
const GUARDRAIL_BLOCKED_BYTES_SQL: &str = "SELECT COALESCE(SUM(r.request_bytes), 0) FROM request_guardrails g JOIN requests r ON r.id = g.request_id WHERE g.guardrail_id = ?1 AND g.blocked = 1 AND g.received_at >= ?2 AND g.received_at < ?3";

/// One row per guardrail that matched a request in the whole hours the range from `from` to `to` touches, from the
/// start of the hour that holds `from` up to and not at the hour ceiling of `to`, ordered by id, through the child
/// table's index led by `received_at`, which the counts read alone and the bytes read walks over the same hours.
pub fn guardrail_counts(
    conn: &Connection,
    from: i64,
    to: i64,
) -> Result<Vec<GuardrailCountRow>, LedgerError> {
    let (start, end) = request_bounds(from, to);
    // The index led by `received_at` carries the guardrail and the verdict too, so the planner reads the index alone
    // over the range and sorts its rows for the group, and seeks the same range for the bytes, whose join reaches
    // `requests` by its primary key.
    let mut rows = conn
        .prepare(GUARDRAIL_COUNTS_SQL)?
        .query_map(params![start, end], |r| {
            Ok(GuardrailCountRow {
                guardrail_id: r.get(0)?,
                observed: r.get::<_, i64>(1)? as u64,
                blocked: r.get::<_, i64>(2)? as u64,
                blocked_bytes: 0,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut bytes = conn.prepare(GUARDRAIL_BLOCKED_BYTES_SQL)?;
    for row in rows.iter_mut().filter(|row| row.blocked > 0) {
        row.blocked_bytes = bytes.query_row(params![row.guardrail_id, start, end], |r| {
            r.get::<_, i64>(0)
        })? as u64;
    }
    Ok(rows)
}

/// The columns the dry run reads off a request row: the facts subjects and the five hints the row keeps.
#[derive(Clone, Debug, PartialEq)]
pub struct SampleRow {
    pub id: String,
    pub received_at: i64,
    pub kind: String,
    pub canonical_model: String,
    pub client: Option<String>,
    pub request_class: Option<String>,
    pub agent_type: Option<String>,
    pub user_agent: Option<String>,
    pub compaction: Option<String>,
    pub context_compacted: Option<String>,
}

/// The pool's sample page before its cursor clause and its order, walked on `requests_received`, kept as a constant
/// so this module's plan tests pin each statement's plan.
const GUARDRAIL_SAMPLE_POOL_SQL: &str = "SELECT r.id, r.received_at, r.kind, r.canonical_model, r.client, r.request_class, r.agent_type, r.user_agent, r.compaction, r.context_compacted FROM requests r WHERE r.pool_id = ?1 AND r.bodies_captured = 1 AND r.kind != 'probe' AND r.received_at >= ?2";
/// The key's, seeking `requests_key`.
const GUARDRAIL_SAMPLE_KEY_SQL: &str = "SELECT r.id, r.received_at, r.kind, r.canonical_model, r.client, r.request_class, r.agent_type, r.user_agent, r.compaction, r.context_compacted FROM requests r WHERE r.key_id = ?1 AND r.bodies_captured = 1 AND r.kind != 'probe' AND r.received_at >= ?2";
/// The clause a page past the first appends, its two binds after the subject's and the window's.
const GUARDRAIL_SAMPLE_CURSOR_SQL: &str =
    " AND (r.received_at < ?3 OR (r.received_at = ?3 AND r.id < ?4))";
/// The order and the limit every page appends last, the limit's bind index written by the caller.
const GUARDRAIL_SAMPLE_ORDER_SQL: &str = " ORDER BY r.received_at DESC, r.id DESC LIMIT ?";

/// The newest captured, non-probe rows of the subject since `since`, newest first, at most `limit`, with the next
/// cursor in `list_requests`'s spelling under `RequestOrder::ReceivedAt` where more exist, its value read as the
/// arrival. Walks `requests_received` for a pool and `requests_key` for a key.
pub fn guardrail_sample_page(
    conn: &Connection,
    subject: &AttachmentSubject,
    since: i64,
    cursor: Option<&RequestCursor>,
    limit: usize,
) -> Result<(Vec<SampleRow>, Option<RequestCursor>), LedgerError> {
    // The pool's walk takes `requests_received` and the key's `requests_key`, both bounded below by the capture
    // window, so a pool or a key whose capture is off scans no months of rows before it answers an empty page.
    let base = match subject {
        AttachmentSubject::Key(_) => GUARDRAIL_SAMPLE_KEY_SQL,
        AttachmentSubject::Pool(_) => GUARDRAIL_SAMPLE_POOL_SQL,
    };
    let mut args: Vec<rusqlite::types::Value> = vec![subject.id().to_string().into(), since.into()];
    let mut after = "";
    if let Some(cursor) = cursor {
        args.push(cursor.value.into());
        args.push(cursor.id.clone().into());
        after = GUARDRAIL_SAMPLE_CURSOR_SQL;
    }
    // One row past the page says whether a next page exists, as `list_requests` reads it.
    args.push(((limit + 1) as i64).into());
    let sql = format!("{base}{after}{GUARDRAIL_SAMPLE_ORDER_SQL}{}", args.len());
    let mut rows = conn
        .prepare(&sql)?
        .query_map(params_from_iter(args), |r| {
            Ok(SampleRow {
                id: r.get(0)?,
                received_at: r.get(1)?,
                kind: r.get(2)?,
                canonical_model: r.get(3)?,
                client: r.get(4)?,
                request_class: r.get(5)?,
                agent_type: r.get(6)?,
                user_agent: r.get(7)?,
                compaction: r.get(8)?,
                context_compacted: r.get(9)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let next = next_page(&mut rows, limit, |r| {
        RequestCursor::of(&r.id, Some(r.received_at))
    });
    Ok((rows, next))
}

/// The captured request body by primary key, `None` where the body row has aged out or its expiry is at or before
/// `now`, since the purge deletes an expired row only on its next pass.
pub fn request_body(conn: &Connection, id: &str, now: i64) -> Result<Option<Vec<u8>>, LedgerError> {
    Ok(conn
        .query_row(
            "SELECT request_body FROM bodies WHERE request_id = ?1 AND expires_at > ?2",
            params![id, now],
            |r| r.get(0),
        )
        .optional()?)
}

/// Whether `request_body` would answer a body, without copying it out: the same row under the same expiry.
pub fn request_body_held(conn: &Connection, id: &str, now: i64) -> Result<bool, LedgerError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM bodies WHERE request_id = ?1 AND expires_at > ?2",
            params![id, now],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// The events of the request's window under its own session, the one its pin is keyed by, and every event that
/// names the request itself, by its `request_id` column. A request still running is read up to `now`, the caller's
/// clock: no event is stamped in the future, so the bound loses nothing and the read stops at the present rather than
/// at the table's end.
pub fn request_events(
    conn: &Connection,
    request: &RequestRecord,
    now: i64,
) -> Result<Vec<EventRecord>, LedgerError> {
    let to = request.finished_at.unwrap_or(now);
    let mut stmt = conn.prepare(concat!(
        event_select!(),
        " WHERE at >= ?1 AND at <= ?2 AND (session_id = ?3 OR request_id = ?4) ORDER BY at, rowid"
    ))?;
    let rows = stmt.query_map(
        params![request.received_at, to, request.session_id, request.id],
        row_to_event,
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

const RECENT_EVENTS_OF_KIND: &str = concat!(
    event_select!(),
    " WHERE kind = ?1 ORDER BY at DESC, rowid DESC LIMIT ?2"
);

/// The newest `limit` events of one kind, newest first.
pub fn recent_events_of_kind(
    conn: &Connection,
    kind: &str,
    limit: usize,
) -> Result<Vec<EventRecord>, LedgerError> {
    let mut stmt = conn.prepare(RECENT_EVENTS_OF_KIND)?;
    let rows = stmt.query_map(params![kind, limit as i64], row_to_event)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

const RECENT_GAPS: &str = concat!(
    event_select!(),
    " WHERE kind = ?3 AND at >= ?1 ORDER BY at DESC LIMIT ?2"
);

/// The newest `limit` `ledger_gap` events at or after `since`, newest first: what the system page lists beside the
/// writer's gap counter.
pub fn recent_gaps(
    conn: &Connection,
    since: i64,
    limit: usize,
) -> Result<Vec<EventRecord>, LedgerError> {
    let mut stmt = conn.prepare(RECENT_GAPS)?;
    let rows = stmt.query_map(params![since, limit as i64, LEDGER_GAP], row_to_event)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// One limit reset's newest use under one holder: the `at` of the newest `limit_reset_claimed` event whose detail
/// reads `outcome` `used`, per account, grant and the detail's `incarnation`. `incarnation` is `None` for the events
/// written without the key, which group together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LimitResetUsed {
    pub account_id: String,
    pub at: i64,
    pub grant_id: String,
    pub incarnation: Option<u64>,
}

/// Every limit reset's newest use per holder the ledger holds, in one seek of `events_kind_at`: one per account, grant
/// and incarnation, and one per account and grant for the uses written without an incarnation.
pub fn limit_reset_uses(conn: &Connection) -> Result<Vec<LimitResetUsed>, LedgerError> {
    let mut stmt = conn.prepare_cached(
        "SELECT account_id, json_extract(detail, '$.grant_id'), json_extract(detail, '$.incarnation'), MAX(at) \
         FROM events \
         WHERE kind = ?1 AND json_extract(detail, '$.outcome') = ?2 AND account_id IS NOT NULL \
         GROUP BY 1, 2, 3",
    )?;
    let rows = stmt.query_map(
        params![LIMIT_RESET_CLAIMED, ClaimOutcome::Used.as_str()],
        |row| {
            Ok(LimitResetUsed {
                account_id: row.get(0)?,
                grant_id: row.get(1)?,
                incarnation: opt_u64(row, 2)?,
                at: row.get(3)?,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

// One invocation declares each kind's constant and the table, so a writer, a fold or a statement that names a kind
// names one the admin's `kinds` filter accepts.
macro_rules! event_kinds {
    ($($name:ident => $word:expr),* $(,)?) => {
        $(pub const $name: &str = $word;)*

        /// Every event kind a ledger holds rows of, alphabetical: the `kinds` key is validated against it and the
        /// decision kinds, and a 400 names a kind outside both.
        pub const EVENT_KINDS: &[&str] = &[$($name),*];
    };
}

event_kinds! {
    ACCOUNT_STATE_CHANGED => "account_state_changed",
    AGENT_REGISTERED => "agent_registered",
    BUDGET_PERIOD_ENDED => "budget_period_ended",
    BUDGET_REACHED => "budget_reached",
    CATALOG_CHANGED => "catalog_changed",
    COOLDOWN_CLEARED => "cooldown_cleared",
    COOLDOWN_SET => "cooldown_set",
    FAST_CREDITS_CHANGED => "fast_credits_changed",
    LEDGER_GAP => "ledger_gap",
    LIMIT_RESET_CLAIMED => "limit_reset_claimed",
    MARK_CLEARED => "mark_cleared",
    MODEL_PERMITTED => "model_permitted",
    MODEL_REJECTED => "model_rejected",
    OVERAGE_ENDED => "overage_ended",
    OVERAGE_STARTED => "overage_started",
    PIN_CREATED => phoebis_routing::PIN_CREATED,
    PIN_EXPIRED => phoebis_routing::PIN_EXPIRED,
    PIN_MIGRATED => phoebis_routing::PIN_MIGRATED,
    // Rows an older build wrote carry it, so the filter keeps reading them. No build emits it.
    PIN_RELEASED => "pin_released",
    PLAN_ENDED => "plan_ended",
    PLAN_RESTORED => "plan_restored",
    POLL_BACKOFF_ENDED => "poll_backoff_ended",
    POLL_BACKOFF_STARTED => "poll_backoff_started",
    POLL_FAILED => "poll_failed",
    REFRESH_FAILED => "refresh_failed",
    REFRESH_SUCCEEDED => "refresh_succeeded",
    REFRESH_UNCERTAIN => "refresh_uncertain",
    REGISTRY_CHANGED => "registry_changed",
    RESERVATION_EXPIRED => "reservation_expired",
    ROUTER_STARTED => "router_started",
    SHEDDING_ROUND => "shedding_round",
    SLOW_DOWN_ENDED => "slow_down_ended",
    SLOW_DOWN_STARTED => "slow_down_started",
    STREAM_INTERRUPTED => "stream_interrupted",
    WARM_PREFIX_EXPIRED => "warm_prefix_expired",
    WIND_DOWN_STARTED => "wind_down_started",
    WINDOW_CLEARED => "window_cleared",
    WINDOW_DROPPED => "window_dropped",
    WINDOW_RESET => "window_reset",
    WINDOW_SPENT => "window_spent",
}

pub const DECISION_KINDS: &[&str] = &["exhausted", "held", "moved", "placed", "refused", "renewed"];

/// The pseudo-kind that names a probe's decision of any kind in `kinds`.
const PROBE_KIND: &str = "probe";

/// The decision kinds that sent the request upstream, and so have an attempt that answered for them: the kinds
/// `completing_attempt` reads.
const DISPATCHING_KINDS: &[&str] = &["moved", "placed", "renewed"];

#[derive(Clone, Debug, Default)]
pub struct RoutingLogFilter {
    pub from: i64,
    pub to: i64,
    pub request: Option<String>,
    /// A session id or its prefix.
    pub session: Option<String>,
    /// Keep the decisions and the events whose `agent_id` equals the value, literally, so a session-level event,
    /// which names no agent, is left out.
    pub agent_id: Option<String>,
    pub keys: Vec<String>,
    pub pools: Vec<String>,
    pub accounts: Vec<String>,
    pub models: Vec<String>,
    /// `None` is every decision and event kind, the probe decisions among them. `Some` is exactly the kinds named,
    /// `probe` the pseudo-kind for a probe decision of any kind.
    pub kinds: Option<LogKinds>,
}

/// The kinds a routing log filter names, sorted once into the statement that reads each.
#[derive(Clone, Debug, Default)]
pub struct LogKinds {
    pub decisions: Vec<String>,
    pub events: Vec<String>,
    /// `probe` was named: a probe decision of any kind.
    pub probes: bool,
}

impl LogKinds {
    /// The names sorted by the statement that reads them, the error the first name no kind and no `probe` answers to.
    pub fn parse(names: &[String]) -> Result<LogKinds, String> {
        let mut kinds = LogKinds::default();
        for name in names {
            let kind = name.as_str();
            let decision = DECISION_KINDS.contains(&kind);
            let event = EVENT_KINDS.contains(&kind);
            if kind != PROBE_KIND && !decision && !event {
                return Err(name.clone());
            }
            kinds.probes |= kind == PROBE_KIND;
            if decision {
                kinds.decisions.push(name.clone());
            }
            if event {
                kinds.events.push(name.clone());
            }
        }
        Ok(kinds)
    }
}

/// `<value>:<id>`, the feature call list's, the guardrail sample's and the request list's cursor: the order key's
/// value on a page's last row and its id, an empty value for a null figure. The page after it starts past that row in
/// the list's order and direction, so under the default order, `received_at` newest first, it reads
/// `<received_at>:<id>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestCursor {
    pub value: Option<i64>,
    pub id: String,
}

impl RequestCursor {
    /// The id may hold a `:` of its own, so the value is read off the first. An empty value is a null figure, which a
    /// key the schema declares not null (`received_at`, `attempts`) never holds, so it answers `None` there.
    pub fn parse(s: &str, order: RequestOrder) -> Option<RequestCursor> {
        let (value, id) = s.split_once(':')?;
        let value = match value {
            "" if order.nullable() => None,
            "" => return None,
            value => Some(value.parse().ok()?),
        };
        Some(RequestCursor {
            value,
            id: id.to_string(),
        })
    }

    pub fn encode(&self) -> String {
        match self.value {
            Some(value) => format!("{value}:{}", self.id),
            None => format!(":{}", self.id),
        }
    }

    fn of(id: &str, value: Option<i64>) -> RequestCursor {
        RequestCursor {
            value,
            id: id.to_string(),
        }
    }
}

/// `<at>:<rank>:<id>`: rank 1 for a decision (`id` is `<request_id>/<seq>`), 0 for an event (`id` its rowid).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoutingLogCursor {
    Decision {
        at: i64,
        request_id: String,
        seq: u32,
    },
    Event {
        at: i64,
        rowid: i64,
    },
}

impl RoutingLogCursor {
    /// The request id may hold a `/` or a `:` of its own, so the seq is read off the last `/`.
    pub fn parse(s: &str) -> Option<RoutingLogCursor> {
        let (at, rest) = s.split_once(':')?;
        let (rank, id) = rest.split_once(':')?;
        let at = at.parse::<i64>().ok()?;
        match rank {
            "1" => {
                let (request_id, seq) = id.rsplit_once('/')?;
                if request_id.is_empty() {
                    return None;
                }
                Some(RoutingLogCursor::Decision {
                    at,
                    request_id: request_id.to_string(),
                    seq: seq.parse().ok()?,
                })
            }
            "0" => Some(RoutingLogCursor::Event {
                at,
                rowid: id.parse().ok()?,
            }),
            _ => None,
        }
    }

    pub fn encode(&self) -> String {
        match self {
            RoutingLogCursor::Decision {
                at,
                request_id,
                seq,
            } => format!("{at}:1:{request_id}/{seq}"),
            RoutingLogCursor::Event { at, rowid } => format!("{at}:0:{rowid}"),
        }
    }

    fn of(row: &RoutingLogRow) -> RoutingLogCursor {
        match row {
            RoutingLogRow::Decision(d) => RoutingLogCursor::Decision {
                at: d.at,
                request_id: d.request_id.clone(),
                seq: d.seq,
            },
            RoutingLogRow::Event(e) => RoutingLogCursor::Event {
                at: e.at,
                rowid: e.id,
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum RoutingLogRow {
    Decision(DecisionListRow),
    Event(EventListRow),
}

/// The summary column parsed, with the joined facts of the completing attempt (the newest attempt row on the
/// decision's account at or after the decision's `attempt`). `attempt` stays the decision's own, `cache` is `None`
/// until the completing attempt has usage, and a `held`, `exhausted` or `refused` decision joins no attempt (`status`
/// and `cache` null).
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionListRow {
    pub request_id: String,
    pub seq: u32,
    pub attempt: u32,
    pub attempt_count: Option<u32>,
    pub at: i64,
    pub kind: String,
    pub probe: bool,
    pub key_id: Option<String>,
    pub pool_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub model: Option<String>,
    pub account_id: Option<String>,
    pub from_account_id: Option<String>,
    pub summary: Value,
    pub cache: Option<CacheFacts>,
    pub status: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CacheFacts {
    pub hit: bool,
    pub read_tokens: u64,
    pub promised_tokens: Option<u64>,
    pub input_tokens: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct EventListRow {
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
    pub detail: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoutingLogPage {
    pub rows: Vec<RoutingLogRow>,
    pub next_cursor: Option<String>,
    /// `(decisions, events)` under the whole filter, answered only under a `request` filter, the one bounded set.
    pub counts: Option<(u64, u64)>,
}

/// The attempt a dispatching decision completed on: the newest attempt row on the decision's own account at or after
/// its attempt, so a retry in place, a refresh replay or a strip retry reads the pass that answered. The account term
/// picks the row in each state that the relay writes, since a request dispatches to one account once. A successor on
/// the same attempt (a credential failure fails over before the wire counter advances) dispatched on another account,
/// so the account term leaves the decision no attempt of its own, and it keeps a successor whose decision never reached
/// the ledger from lending its answer.
fn completing_attempt() -> String {
    format!(
        "CASE WHEN d.kind IN ({}) THEN (SELECT MAX(x.attempt) FROM attempts x WHERE x.request_id = d.request_id AND x.account_id = d.account_id AND x.attempt >= d.attempt) END",
        sql_list(DISPATCHING_KINDS)
    )
}

/// The completing attempt's columns the log reads, every field `None` where none joined.
struct Answered {
    status: Option<u16>,
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_5m_tokens: Option<u64>,
    cache_write_1h_tokens: Option<u64>,
}

impl Answered {
    /// The five columns from `at` on, in the order both statements select them.
    fn read(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Answered> {
        Ok(Answered {
            status: r.get::<_, Option<i64>>(at)?.map(|n| n as u16),
            input_tokens: opt_u64(r, at + 1)?,
            cache_read_tokens: opt_u64(r, at + 2)?,
            cache_write_5m_tokens: opt_u64(r, at + 3)?,
            cache_write_1h_tokens: opt_u64(r, at + 4)?,
        })
    }

    /// `finish` writes usage onto the attempt that answered alone, so an attempt without any is not one to judge.
    fn has_usage(&self) -> bool {
        self.input_tokens.is_some()
            || self.cache_read_tokens.is_some()
            || self.cache_write_5m_tokens.is_some()
            || self.cache_write_1h_tokens.is_some()
    }

    /// The hit by the rule `placements` counts: a `content` rung reads up to the entry's promise, and anything else
    /// hits on a read at all, since a static entry's size is not on the usage.
    fn cache(&self, summary: &Value) -> Option<CacheFacts> {
        if !self.has_usage() {
            return None;
        }
        let read = self.cache_read_tokens.unwrap_or(0);
        let promised = summary["rung"]["prefix_tokens"].as_u64();
        let hit = match summary["rung"]["rung"].as_str() {
            Some("content") => read >= promised.unwrap_or(0),
            _ => read > 0,
        };
        Some(CacheFacts {
            hit,
            read_tokens: read,
            promised_tokens: promised,
            input_tokens: self.input_tokens.unwrap_or(0),
        })
    }
}

/// The most named accounts that the event page reads an arm each for. SQLite refuses a compound of more than 500 terms
/// and the route caps no list, so a longer list keeps the one read under the Account filter's OR. At this bound of 64
/// the compound holds 65 terms with the moves' arm, far under that limit.
const ACCOUNT_ARMS: usize = 64;

/// One statement's clauses and their arguments, over alias `d` for the decisions or `e` for the events.
struct LogStatement {
    clauses: Vec<String>,
    args: Vec<rusqlite::types::Value>,
    /// The Account filter's arms, on a table where one kind fills `from_account_id`. The clause stays for the counts
    /// and for a list longer than `ACCOUNT_ARMS`, and the event page reads an arm per account and one for the moves
    /// in its place.
    accounts: Option<AccountArms>,
}

/// The Account filter's clause by its place in `clauses`, the bind numbers of the named accounts, and the moves' term
/// that the clause holds.
struct AccountArms {
    place: usize,
    binds: std::ops::Range<usize>,
    moves: String,
}

impl LogStatement {
    /// `kind` is the one kind whose rows fill `from_account_id` on the table, or `None` where rows of several kinds
    /// fill it.
    fn new(alias: &str, kind: Option<&str>, filter: &RoutingLogFilter) -> LogStatement {
        let mut args: Vec<rusqlite::types::Value> = vec![filter.from.into(), filter.to.into()];
        let range = format!("{alias}.at BETWEEN ?1 AND ?2");
        let mut clauses = vec![range.clone()];
        if let Some(request) = &filter.request {
            args.push(request.clone().into());
            clauses.push(format!("{alias}.request_id = ?{}", args.len()));
        }
        if let Some(session) = &filter.session {
            args.push(session.clone().into());
            let exact = args.len();
            args.push(format!("{}%", literal_like(session)).into());
            clauses.push(format!(
                "({alias}.session_id = ?{exact} OR {alias}.session_id LIKE ?{} ESCAPE '{ESCAPE}')",
                exact + 1
            ));
        }
        if let Some(agent_id) = &filter.agent_id {
            args.push(agent_id.clone().into());
            clauses.push(format!("{alias}.agent_id = ?{}", args.len()));
        }
        in_list(
            &format!("{alias}.key_id"),
            &filter.keys,
            &mut args,
            &mut clauses,
        );
        in_list(
            &format!("{alias}.pool_id"),
            &filter.pools,
            &mut args,
            &mut clauses,
        );
        in_list(
            &format!("{alias}.model"),
            &filter.models,
            &mut args,
            &mut clauses,
        );
        let mut accounts = None;
        if !filter.accounts.is_empty() {
            let first = args.len() + 1;
            let marks = bind_all(&filter.accounts, &mut args);
            let place = clauses.len();
            let binds = first..args.len() + 1;
            let moves = kind.map(|kind| {
                format!("{alias}.kind = '{kind}' AND {alias}.from_account_id IN ({marks})")
            });
            // No index leads with `from_account_id`, so an arm on that column alone walks the whole range. A move is
            // the one event that fills it, and with its kind named the arm seeks the index on `(kind, at)`. Each arm
            // repeats the range, since the planner binds the outer range to neither arm's seek, and a seek without it
            // reads each event of the account, or each move, that the ledger holds.
            clauses.push(match &moves {
                Some(moves) => format!(
                    "(({alias}.account_id IN ({marks}) AND {range}) OR ({moves} AND {range}))"
                ),
                None => format!(
                    "({alias}.account_id IN ({marks}) OR {alias}.from_account_id IN ({marks}))"
                ),
            });
            accounts = moves.map(|moves| AccountArms {
                place,
                binds,
                moves,
            });
        }
        LogStatement {
            clauses,
            args,
            accounts,
        }
    }

    fn sql(&self) -> String {
        self.clauses.join(" AND ")
    }
}

/// `None` when the kinds name no decision, so the statement is never run.
fn decision_statement(filter: &RoutingLogFilter) -> Option<LogStatement> {
    let mut statement = LogStatement::new("d", None, filter);
    if let Some(kinds) = &filter.kinds {
        let of_kind = (!kinds.decisions.is_empty()).then(|| {
            format!(
                "d.kind IN ({})",
                bind_all(&kinds.decisions, &mut statement.args)
            )
        });
        let clause = match (of_kind, kinds.probes) {
            (None, false) => return None,
            (None, true) => "d.probe = 1".to_string(),
            (Some(kind), false) => format!("{kind} AND d.probe = 0"),
            (Some(kind), true) => format!("(({kind} AND d.probe = 0) OR d.probe = 1)"),
        };
        statement.clauses.push(clause);
    }
    Some(statement)
}

/// `None` when the kinds name no event kind, so the statement is never run.
fn event_statement(filter: &RoutingLogFilter) -> Option<LogStatement> {
    let mut statement = LogStatement::new("e", Some(PIN_MIGRATED), filter);
    if let Some(kinds) = &filter.kinds {
        if kinds.events.is_empty() {
            return None;
        }
        in_list(
            "e.kind",
            &kinds.events,
            &mut statement.args,
            &mut statement.clauses,
        );
    }
    Some(statement)
}

/// The page of decisions and events under `filter`, newest first under `Direction::Desc` (the default) with the
/// decisions before the events at one `at`, and oldest first under `Asc`, the exact reverse. Two statements rather than
/// a `UNION ALL`, so each walks its own index, merged here by the same key the cursor names.
pub fn list_routing_log(
    conn: &Connection,
    filter: &RoutingLogFilter,
    dir: Direction,
    cursor: Option<&RoutingLogCursor>,
    limit: usize,
) -> Result<RoutingLogPage, LedgerError> {
    on_one_snapshot(conn, |conn| {
        let decisions = decision_statement(filter);
        let events = event_statement(filter);
        let counts = match &filter.request {
            Some(_) => Some((
                count_of(conn, "decisions d", decisions.as_ref())?,
                count_of(conn, "events e", events.as_ref())?,
            )),
            None => None,
        };
        let page = (limit + 1) as i64;
        let mut decided = match decisions {
            Some(statement) => decision_rows(conn, statement, dir, cursor, page)?,
            None => Vec::new(),
        }
        .into_iter()
        .peekable();
        let mut evented = match events {
            Some(statement) => event_rows(conn, statement, dir, cursor, page)?,
            None => Vec::new(),
        }
        .into_iter()
        .peekable();
        // Both lists arrive in the page's order, so the merge takes the decision whenever its `(at, rank)` comes first
        // in that order, as `Direction::past_across` ranks them.
        let mut rows = Vec::with_capacity(limit + 1);
        while rows.len() <= limit {
            let take_decision = match (decided.peek(), evented.peek()) {
                (Some(d), Some(e)) => match dir {
                    Direction::Desc => (d.at, 1) > (e.at, 0),
                    Direction::Asc => (d.at, 1) < (e.at, 0),
                },
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (None, None) => break,
            };
            rows.push(if take_decision {
                RoutingLogRow::Decision(decided.next().expect("peeked"))
            } else {
                RoutingLogRow::Event(evented.next().expect("peeked"))
            });
        }
        let next_cursor = next_page(&mut rows, limit, |row| RoutingLogCursor::of(row).encode());
        Ok(RoutingLogPage {
            rows,
            next_cursor,
            counts,
        })
    })
}

/// The routing log's decision page statement and its binds, spelled once so the seeded plan test explains the statement
/// the read runs, its binds and its order included.
fn decision_rows_statement(
    mut statement: LogStatement,
    dir: Direction,
    cursor: Option<&RoutingLogCursor>,
    page: i64,
) -> (String, Vec<rusqlite::types::Value>) {
    let n = statement.args.len() + 1;
    let past = dir.past();
    match cursor {
        None => {}
        Some(RoutingLogCursor::Decision {
            at,
            request_id,
            seq,
        }) => {
            statement.args.push((*at).into());
            statement.args.push(request_id.clone().into());
            statement.args.push((*seq).into());
            statement.clauses.push(format!(
                "(d.at {past} ?{n} OR (d.at = ?{n} AND (d.request_id {past} ?{} OR (d.request_id = ?{} AND d.seq {past} ?{}))))",
                n + 1,
                n + 1,
                n + 2
            ));
        }
        Some(RoutingLogCursor::Event { at, .. }) => {
            statement.args.push((*at).into());
            let op = dir.past_across(1, 0);
            statement.clauses.push(format!("d.at {op} ?{n}"));
        }
    }
    statement.args.push(page.into());
    let dir = dir.sql();
    let sql = format!(
        "SELECT d.request_id, d.seq, d.attempt, d.at, d.kind, d.probe, d.key_id, d.pool_id, d.session_id, \
         d.agent_id, d.model, d.account_id, d.from_account_id, d.summary, r.attempts, a.upstream_status, \
         a.input_tokens, a.cache_read_tokens, a.cache_write_5m_tokens, a.cache_write_1h_tokens \
         FROM decisions d LEFT JOIN requests r ON r.id = d.request_id \
         LEFT JOIN attempts a ON a.request_id = d.request_id AND a.attempt = ({completing}) \
         WHERE {} ORDER BY d.at {dir}, d.request_id {dir}, d.seq {dir} LIMIT ?{}",
        statement.sql(),
        statement.args.len(),
        completing = completing_attempt(),
    );
    (sql, statement.args)
}

/// Up to `page` decisions past `cursor`, each with the facts of the attempt that completed it.
fn decision_rows(
    conn: &Connection,
    statement: LogStatement,
    dir: Direction,
    cursor: Option<&RoutingLogCursor>,
    page: i64,
) -> Result<Vec<DecisionListRow>, LedgerError> {
    let (sql, args) = decision_rows_statement(statement, dir, cursor, page);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(args), |r| {
            Ok((
                DecisionListRow {
                    request_id: r.get(0)?,
                    seq: r.get(1)?,
                    attempt: r.get(2)?,
                    attempt_count: r.get(14)?,
                    at: r.get(3)?,
                    kind: r.get(4)?,
                    probe: r.get(5)?,
                    key_id: r.get(6)?,
                    pool_id: r.get(7)?,
                    session_id: r.get(8)?,
                    agent_id: r.get(9)?,
                    model: r.get(10)?,
                    account_id: r.get(11)?,
                    from_account_id: r.get(12)?,
                    summary: Value::Null,
                    cache: None,
                    status: None,
                },
                r.get::<_, String>(13)?,
                Answered::read(r, 15)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(row, summary, answered)| {
            let summary: Value = serde_json::from_str(&summary)?;
            Ok(DecisionListRow {
                cache: answered.cache(&summary),
                status: answered.status,
                summary,
                ..row
            })
        })
        .collect()
}

/// The routing log's event page statement and its binds, spelled once so the plan case explains the statement the
/// read runs, its binds and its order included. Under an Account filter it reads one arm per named account and one for
/// the moves, each with the page's clauses, order and limit, and the `UNION` lists a move between two named accounts
/// once. Each account's arm seeks its index in the page's order and stops at a page. The moves' arm reads the range's
/// moves in that order until it holds a page, since no index leads with `from_account_id`, so it reads each move of the
/// range where the named accounts left few. A list longer than `ACCOUNT_ARMS` keeps the one read under the Account
/// filter's OR.
fn event_rows_statement(
    mut statement: LogStatement,
    dir: Direction,
    cursor: Option<&RoutingLogCursor>,
    page: i64,
) -> (String, Vec<rusqlite::types::Value>) {
    let n = statement.args.len() + 1;
    let past = dir.past();
    match cursor {
        None => {}
        Some(RoutingLogCursor::Decision { at, .. }) => {
            statement.args.push((*at).into());
            let op = dir.past_across(0, 1);
            statement.clauses.push(format!("e.at {op} ?{n}"));
        }
        Some(RoutingLogCursor::Event { at, rowid }) => {
            statement.args.push((*at).into());
            statement.args.push((*rowid).into());
            statement.clauses.push(format!(
                "(e.at {past} ?{n} OR (e.at = ?{n} AND e.rowid {past} ?{}))",
                n + 1
            ));
        }
    }
    statement.args.push(page.into());
    let limit = statement.args.len();
    let dir = dir.sql();
    let read = |clauses: &[String]| {
        format!(
            "SELECT e.rowid AS rowid, e.at AS at, e.kind, e.account_id, e.key_id, e.pool_id, e.session_id, \
             e.agent_id, e.model, e.request_id, e.actor, e.detail FROM events e WHERE {} \
             ORDER BY e.at {dir}, e.rowid {dir} LIMIT ?{limit}",
            clauses.join(" AND ")
        )
    };
    let sql = match &statement.accounts {
        Some(accounts) if accounts.binds.len() <= ACCOUNT_ARMS => {
            let mut terms = accounts
                .binds
                .clone()
                .map(|n| format!("e.account_id = ?{n}"))
                .collect::<Vec<_>>();
            terms.push(accounts.moves.clone());
            let mut clauses = statement.clauses.clone();
            let arms = terms
                .into_iter()
                .map(|term| {
                    clauses[accounts.place] = term;
                    format!("SELECT * FROM ({})", read(&clauses))
                })
                .collect::<Vec<_>>();
            format!(
                "{} ORDER BY at {dir}, rowid {dir} LIMIT ?{limit}",
                arms.join(" UNION ")
            )
        }
        _ => read(&statement.clauses),
    };
    (sql, statement.args)
}

/// Up to `page` events past `cursor`, each with its detail decoded.
fn event_rows(
    conn: &Connection,
    statement: LogStatement,
    dir: Direction,
    cursor: Option<&RoutingLogCursor>,
    page: i64,
) -> Result<Vec<EventListRow>, LedgerError> {
    let (sql, args) = event_rows_statement(statement, dir, cursor, page);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(args), |r| {
        Ok(EventListRow {
            id: r.get(0)?,
            at: r.get(1)?,
            kind: r.get(2)?,
            account_id: r.get(3)?,
            key_id: r.get(4)?,
            pool_id: r.get(5)?,
            session_id: r.get(6)?,
            agent_id: r.get(7)?,
            model: r.get(8)?,
            request_id: r.get(9)?,
            actor: r.get(10)?,
            detail: detail_json(r.get::<_, Option<String>>(11)?.as_deref()),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn count_of(
    conn: &Connection,
    table: &str,
    statement: Option<&LogStatement>,
) -> Result<u64, LedgerError> {
    let Some(statement) = statement else {
        return Ok(0);
    };
    let count: i64 = conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE {}", statement.sql()),
        params_from_iter(&statement.args),
        |r| r.get(0),
    )?;
    Ok(count as u64)
}

/// The decision record decoded from its frame with `outcome.completion` merged in, or `None` when the row is absent.
pub fn decision_record(
    conn: &Connection,
    request_id: &str,
    seq: u32,
) -> Result<Option<Value>, LedgerError> {
    let row = conn
        .query_row(
            &format!(
                "SELECT d.kind, d.account_id, d.summary, d.record, d.cache_map, r.held, a.upstream_status, \
                 a.input_tokens, a.cache_read_tokens, a.cache_write_5m_tokens, a.cache_write_1h_tokens, a.finished_at, \
                 a.input_transformations \
                 FROM decisions d LEFT JOIN requests r ON r.id = d.request_id \
                 LEFT JOIN attempts a ON a.request_id = d.request_id AND a.attempt = ({completing}) \
                 WHERE d.request_id = ?1 AND d.seq = ?2",
                completing = completing_attempt(),
            ),
            params![request_id, seq],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    Answered::read(r, 6)?,
                    r.get::<_, Option<i64>>(11)?,
                    crate::db::transformations_at(r, 12)?,
                ))
            },
        )
        .optional()?;
    let Some((kind, account_id, summary, frame, cache_map, held, answered, completed_at, dropped)) =
        row
    else {
        return Ok(None);
    };
    let mut record = crate::record::decode_record(&frame)?;
    let completion = if DISPATCHING_KINDS.contains(&kind.as_str()) {
        let summary: Value = serde_json::from_str(&summary)?;
        let cache = answered.cache(&summary);
        let held = detail_json(held.as_deref());
        // A wait that ran out puts its account among the attempted, so a dispatch to an account the request waited on
        // is the one its freed slot took.
        let freed = held["waited_on"]
            .as_array()
            .is_some_and(|waited| waited.iter().any(|w| w.as_str() == account_id.as_deref()));
        serde_json::json!({
            "status": answered.status,
            "cache_read_tokens": cache.as_ref().map(|c| c.read_tokens),
            "input_tokens": cache.as_ref().map(|c| c.input_tokens),
            "cache_write_tokens": cache.as_ref().map(|_| {
                answered.cache_write_5m_tokens.unwrap_or(0)
                    + answered.cache_write_1h_tokens.unwrap_or(0)
            }),
            "promised_tokens": summary["rung"]["prefix_tokens"].as_u64(),
            "hit": cache.as_ref().map(|c| c.hit),
            "held_ms": held["held_ms"].clone(),
            "freed": freed,
            "cache_map_written": detail_json(cache_map.as_deref()),
            "completed_at": completed_at,
            "input_transformations": dropped,
        })
    } else {
        Value::Null
    };
    if let Some(outcome) = record.get_mut("outcome").and_then(Value::as_object_mut) {
        outcome.insert("completion".into(), completion);
    }
    let mut answer = serde_json::Map::new();
    answer.insert("request_id".into(), request_id.into());
    answer.insert("seq".into(), seq.into());
    answer.extend(record);
    Ok(Some(Value::Object(answer)))
}

/// The `pin_migrated` events of `[from, to)` counted by reason per account, so a page with several pools reads the
/// events once and sums each pool's members in memory. An account without a move is absent. The reason is the move's
/// `detail.reason`, `unknown` when the event named none, and the read takes the events table's `(kind, at)` index
/// rather than an hourly rollup bucket, so a pool card's "last hour" figure is the last hour exactly.
pub fn pin_migrations_by_account_and_reason(
    conn: &Connection,
    from: i64,
    to: i64,
) -> Result<BTreeMap<String, BTreeMap<String, u64>>, LedgerError> {
    let mut stmt = conn.prepare(
        "SELECT account_id, detail FROM events WHERE kind = ?3 AND at >= ?1 AND at < ?2",
    )?;
    let rows = stmt.query_map(params![from, to, PIN_MIGRATED], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
        ))
    })?;
    let mut out: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for row in rows {
        let (account_id, detail) = row?;
        let Some(account_id) = account_id else {
            continue;
        };
        let reason = migration_reason(&detail_json(detail.as_deref())).to_string();
        *out.entry(account_id)
            .or_default()
            .entry(reason)
            .or_insert(0) += 1;
    }
    Ok(out)
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TokenSplit {
    pub cache_read: u64,
    pub cache_write_1h: u64,
    pub cache_write_5m: u64,
    pub output: u64,
    pub thinking: u64,
    pub uncached_input: u64,
    pub web_fetch: u64,
    pub web_search: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CostSplitJson {
    pub cache_read: f64,
    pub cache_write: f64,
    pub cache_write_1h: f64,
    pub cache_write_5m: f64,
    pub input: f64,
    pub output: f64,
    pub thinking: f64,
    pub web_search: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Histograms {
    pub duration_ms: Vec<u64>,
    pub output_tps: Vec<u64>,
    pub ttfb_ms: Vec<u64>,
    pub ttft_ms: Vec<u64>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Quartet {
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
}

impl Quartet {
    fn of(h: &Histogram) -> Quartet {
        Quartet {
            p50: h.percentile(0.5),
            p90: h.percentile(0.9),
            p95: h.percentile(0.95),
            p99: h.percentile(0.99),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Percentiles {
    pub duration_ms: Quartet,
    pub output_tps: Quartet,
    pub ttfb_ms: Quartet,
    pub ttft_ms: Quartet,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct KeptWarm {
    pub requests: u64,
    pub tokens_5m: u64,
    pub tokens_1h: u64,
    /// The credits whose request a plan account served, so a reader tells an unpriced plan credit from billed ones.
    pub plan_requests: u64,
    /// The plan-served credits' reads, split by TTL as `tokens_5m` and `tokens_1h` are.
    pub plan_tokens_5m: u64,
    pub plan_tokens_1h: u64,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct ProbeCounts {
    pub failed: u64,
    pub held: u64,
    pub ok: u64,
    /// The answered probes a plan account served.
    pub plan_ok: u64,
    pub skipped: u64,
    /// The probes of `failed` that the router refused with no attempt.
    pub unsent_failed: u64,
}

/// The part of one probe row the probe counts read: its outcome counters, its count of the failed probes that hold no
/// attempt and its funding. The ledger's group fold reads it off a `RollupRow` and the keepalive overview's fold off
/// the narrower row it reads, so both take one rule.
#[derive(Clone, Copy, Debug)]
pub struct ProbeView {
    pub exhausted: u64,
    pub failed: u64,
    pub funding: Funding,
    pub incomplete: u64,
    pub probe_unsent: u64,
    pub probes_held: u64,
    pub probes_skipped: u64,
    pub rate_limited: u64,
    pub rejected: u64,
    pub succeeded: u64,
}

impl ProbeView {
    /// The failed outcomes summed. `ProbeCounts::failed` counts them, and the fold sets `probe_unsent` on the same sum,
    /// so `unsent_failed` stays a part of `failed`.
    pub fn failures(&self) -> u64 {
        self.failed + self.rate_limited + self.exhausted + self.rejected + self.incomplete
    }
}

impl ProbeCounts {
    /// Folds in the counts of one probe row: a probe's own request row carries its outcome, and the engine's deltas
    /// carry what never ran. `plan_ok` reads the row's funding, which a sum of rows would no longer key.
    pub fn add_row(&mut self, row: ProbeView) {
        self.failed += row.failures();
        self.held += row.probes_held;
        self.ok += row.succeeded;
        if row.funding == Funding::Plan {
            self.plan_ok += row.succeeded;
        }
        self.skipped += row.probes_skipped;
        self.unsent_failed += row.probe_unsent;
    }
}

/// Whether every group of a read holds one account's rows, the one place the own-window shares add: the account
/// grouping, or a filter naming exactly one account under any grouping. A read answers the shares only there, since
/// shares of different accounts' windows do not add, and each row's own account tier prices it.
fn holds_one_account(by: GroupBy, accounts: &[String]) -> bool {
    by == GroupBy::Account || names_one_account(accounts)
}

/// Whether a filter names exactly one account, a name given twice counting once. The burn route gates its `unit` on
/// it, so the unit and the shares answer under one condition.
pub fn names_one_account(accounts: &[String]) -> bool {
    accounts.iter().collect::<BTreeSet<_>>().len() == 1
}

/// The read and write halves of a group's plan-funded cache in the Pro-week figure.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CacheEquivalent {
    pub read: f64,
    pub write: f64,
}

/// The plan-funded probe rows in the Pro-week figure and the wasted probes' own counts priced in it.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct ProbeEquivalent {
    pub cost: f64,
    pub wasted: f64,
}

/// One Pro-week figure summed row by row: `None` once a plan row with tokens priced nothing, so a partial sum never
/// reads as the whole, `Some(0.0)` while no plan row has been added.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct EquivalentSum(Latch);

impl EquivalentSum {
    /// A `None` latches the sum only on a row with tokens, as a row with no token charged nothing.
    fn add(&mut self, figure: Option<f64>, tokens: u64) {
        if figure.is_some() || tokens > 0 {
            self.0.add(figure);
        }
    }

    pub(crate) fn figure(self) -> Option<f64> {
        match self.0 {
            Latch::Idle => Some(0.0),
            latch => latch.figure(),
        }
    }
}

/// Two sums of the Pro-week figure added: a `None` stays `None`, since either sum already met a plan row that priced
/// nothing.
pub fn add_figures(sum: Option<f64>, figure: Option<f64>) -> Option<f64> {
    sum.zip(figure).map(|(sum, figure)| sum + figure)
}

/// One part of a row priced for a reader that sums across models, its figures as `shared_of` reads them.
fn shared_figures(
    row: &RollupRow,
    part: Part,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> (f64, f64, Option<f64>) {
    shared_of(
        &priced(row, part, prices, costs, now),
        row.funding_kind(),
        part.counts.usage,
    )
}

/// A priced usage's dollars, the billed part of them, and its Pro-week figure as a sum of one row, so a billed row
/// reads zero and a plan row with tokens the cost model cannot price `None`. A billed row's figure is `None` too,
/// since dollars fund it, and adds nothing.
fn shared_of(priced: &Priced, funding: Funding, usage: PinUsage) -> (f64, f64, Option<f64>) {
    let usd = priced.usd.as_ref().map_or(0.0, |usd| usd.total());
    let mut equivalent = EquivalentSum::default();
    if funding == Funding::Plan {
        equivalent.add(priced.equivalent, tokens_of(usage));
    }
    let billed = if funding == Funding::Plan { 0.0 } else { usd };
    (usd, billed, equivalent.figure())
}

#[derive(Clone, Debug, Serialize)]
pub struct GroupRow {
    pub key: String,
    pub label: String,
    /// The key's id under `group_by=key`, so a reader prints the holder's creation in its own zone. Absent for
    /// another dimension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    /// An earlier holder's `created_at` in Unix milliseconds, 0 for a generation with no creation time. Absent for
    /// the live key, the reserved id and another dimension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_created_at: Option<i64>,
    pub requests: u64,
    pub succeeded: u64,
    pub rate_limited: u64,
    pub failed: u64,
    /// The requests that ended canceled under `client_gone`, a client that left before its answer ended, counted apart
    /// from `failed` and in `requests`.
    pub client_canceled: u64,
    pub exhausted: u64,
    pub rejected: u64,
    pub attempts: u64,
    pub failovers: u64,
    pub incomplete: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub uncached: u64,
    /// The uncached requests that could not read a cache, a part of `uncached`: the token counts, and the requests
    /// whose body marked no cache and read and wrote nothing.
    pub uncacheable: u64,
    pub expired_between_turns: u64,
    pub tokens: TokenSplit,
    pub cost: CostSplitJson,
    pub cost_usd: f64,
    pub errors: BTreeMap<String, u64>,
    /// The refused requests of the group, the sum of `refusals`, not in `requests`.
    pub refused: u64,
    /// The refused requests of the group by error code.
    pub refusals: BTreeMap<String, u64>,
    pub cache_miss_reasons: BTreeMap<String, u64>,
    /// Per miss reason, the requests under it whose serving attempt read `HIT_SHARE_PERCENT` percent or more of its
    /// prompt from the cache. A reason with none is left out.
    pub cache_miss_reason_hits: BTreeMap<String, u64>,
    /// The requests per `<type>.<reason>` key of the blocks their serving attempt's answer dropped, each counted once
    /// under each key it listed, without the store's three reserved keys.
    pub input_transformations: BTreeMap<String, u64>,
    /// The moved requests whose serving attempt's answer dropped a block under an account reason.
    pub input_transformations_moved: u64,
    /// The requests whose serving attempt's answer listed no dropped block.
    pub input_transformations_none: u64,
    /// The requests whose serving attempt's answer carried the dropped-blocks member, whatever it listed.
    pub input_transformations_reported: u64,
    pub histograms: Histograms,
    pub percentiles: Percentiles,
    pub kept_warm: KeptWarm,
    pub probes: ProbeCounts,
    pub probe_cost_usd: f64,
    pub wasted_probes: u64,
    pub wasted_probe_usd: f64,
    pub wasted_probe_reasons: BTreeMap<String, u64>,
    /// Keyed by window id, `five_hour`, `seven_day` and the model week, each plan row priced under the account tier
    /// it recorded. A window is absent where a plan row with a tier could not be priced on it, never for a row whose
    /// model the window does not apply to. `None` for a group whose rows carry no tier (an api_key group, an oauth
    /// group whose profile was not read, the rows folded before the tier was recorded) and wherever the read's
    /// groups do not each hold one account's rows.
    pub cost_shares: Option<IndexMap<&'static str, f64>>,
    /// The plan-funded requests and output tokens the shares and the equivalent are summed over, under every grouping.
    /// A figure per 1k output tokens divides by the second, and one per request by the first less `unserved_requests`.
    pub plan_requests: u64,
    pub plan_output_tokens: u64,
    /// The part of `plan_requests` that no account served, which a figure per request leaves out.
    pub unserved_requests: u64,
    /// The plan rows as the Pro-week figure, under every grouping: `None` where a plan row with tokens priced
    /// nothing, a model without a weight, and 0 for a group with no plan row.
    pub cost_equivalent: Option<f64>,
    /// The plan rows' cache reads and writes in the Pro-week figure, `None` as `cost_equivalent` is.
    pub cache_equivalent: Option<CacheEquivalent>,
    /// The plan-funded probe rows and their wasted counts in the Pro-week figure, `None` where a probe row or a wasted
    /// count priced nothing.
    pub probe_equivalent: Option<ProbeEquivalent>,
    /// The kept-warm requests' saving, gross of the probes: the write each count avoided at its TTL's rate less the
    /// read it paid, summed over the group's rows.
    pub saving_usd: f64,
    /// The saving in the Pro-week figure, under every grouping, `None` where a kept-warm count priced nothing.
    pub saving_equivalent: Option<f64>,
    /// The dollars of the billed rows alone (`fast`, `overage`, `billed`).
    pub billed_usd: f64,
    pub billed: CostSplitJson,
    /// The plan rows' Pro-week figure by token kind, `None` where `cost_equivalent` is. `input`, `cache_read`,
    /// `cache_write` and `output` sum to `cost_equivalent`, and `cache_write_5m`, `cache_write_1h` and `thinking` are
    /// shares of `cache_write` and of `output`.
    pub equivalent_split: Option<IndexMap<&'static str, f64>>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SeriesPoint {
    pub at: i64,
    pub groups: Vec<GroupRow>,
}

phoebis_store::text_enum! {
    plain deserialize
    /// Which rows a read keeps by who paid for them, off the funding each row was recorded under: `Billed` the billed,
    /// overage, fast and usage-based rows, `Plan` the plan rows. The two partition the rows, so their sums add up to
    /// the unfiltered sum, and the registry's later state moves no row.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum FundingFilter {
        Billed => "billed",
        Plan => "plan",
    }
}

#[derive(Clone, Debug, Default)]
pub struct RollupFilter {
    /// A value is a key id, which names the rows of the key holding it now, or `<id>@<generation>`, which
    /// names an earlier holder's.
    pub keys: Vec<String>,
    pub pools: Vec<String>,
    pub accounts: Vec<String>,
    pub models: Vec<String>,
    pub kinds: Vec<String>,
    /// Patterns under the wildcard grammar; a row matches when any pattern matches its agent in full.
    pub user_agents: Patterns,
    /// Under `group_by=user_agent`, each pattern names a group and a row falls in the first that matches it;
    /// a row no pattern matches groups under `other`. Empty means every agent is its own group.
    pub user_agent_groups: Patterns,
    /// Patterns under the wildcard grammar; a row matches when any pattern matches its client in full.
    pub clients: Patterns,
    pub include_probes: bool,
    /// Applied in memory, off the key's funding word. `None` keeps every row.
    pub funding: Option<FundingFilter>,
}

impl RollupFilter {
    /// Whether a probe row counts as a request: the flag, or a kind filter that asked for probes outright.
    /// The probe side of a group is summed either way, so the probe cost and the wasted probes read the same under
    /// both.
    pub fn probes_counted(&self) -> bool {
        self.include_probes || self.kinds.iter().any(|k| k == Kind::Probe.as_str())
    }

    /// The fixed filters and the pattern filters as the read binds them, each key selector resolved as
    /// `LiveKeys::selects` reads it: the reserved id at any generation, every other selector at the lifetime
    /// `lifetime_of` answers. `None` when the filter names keys and none of them names a lifetime, which selects no row
    /// rather than every row.
    pub fn rollup_select(&self, live: &LiveKeys) -> Option<RollupSelect> {
        Some(RollupSelect {
            pools: self.pools.clone(),
            accounts: self.accounts.clone(),
            kinds: self.kinds.clone(),
            models: canonical_models(&self.models),
            keys: key_selectors(&self.keys, live)?,
            clients: self.clients.to_vec(),
            user_agents: self.user_agents.to_vec(),
            ..RollupSelect::default()
        })
    }
}

phoebis_store::text_enum! {
    plain deserialize
    /// A dimension the analytics group their rows by.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum GroupBy {
        Account => "account",
        All => "all",
        Classifier => "classifier",
        Client => "client",
        Effort => "effort",
        Key => "key",
        Kind => "kind",
        Model => "model",
        Pool => "pool",
        RequestClass => "request_class",
        Speed => "speed",
        UserAgent => "user_agent",
    }
}

/// The group a pattern list files an agent under when no pattern matches.
pub const OTHER_AGENTS: &str = "other";

/// The live keys' generations by id, from the registry snapshot: what tells a row of the current holder from a
/// row of an earlier one wherever a figure is attributed to a key.
#[derive(Clone, Debug, Default)]
pub struct LiveKeys(pub BTreeMap<String, i64>);

impl LiveKeys {
    pub fn from_snapshot(snapshot: &phoebis_routing::RegistrySnapshot) -> LiveKeys {
        LiveKeys(
            snapshot
                .keys()
                .map(|k| (k.id.clone(), k.created_at))
                .collect(),
        )
    }

    /// The totals of each id's live generation out of an answer per key and generation, so a key's figures never
    /// carry an earlier holder's. An id no live key holds, and a live key whose generation read no rows, are left out.
    pub fn live_totals(
        &self,
        by_generation: BTreeMap<String, BTreeMap<i64, Totals>>,
    ) -> BTreeMap<String, Totals> {
        by_generation
            .into_iter()
            .filter_map(|(id, mut generations)| {
                let totals = generations.remove(self.0.get(&id)?)?;
                Some((id, totals))
            })
            .collect()
    }

    /// The group a rollup row falls in under `group_by=key`: the id alone for the live generation,
    /// `<id>@<generation>` for any other, the reserved id as itself.
    pub fn key_of(&self, row: &RollupRow) -> String {
        if row.key_id == UNATTRIBUTED || self.0.get(&row.key_id) == Some(&row.key_generation) {
            return row.key_id.clone();
        }
        format!("{}@{}", row.key_id, row.key_generation)
    }

    /// The lifetime a `keys=` selector names: a bare id is `(id, the live generation)`, `<id>@<generation>` is
    /// that pair; `None` for a bare id no live key holds, a malformed generation, or the reserved id.
    pub fn lifetime_of<'s>(&self, selector: &'s str) -> Option<(&'s str, i64)> {
        if selector == UNATTRIBUTED {
            return None;
        }
        match selector.rsplit_once('@') {
            // The reserved id has no generation of its own; `-` alone names its rows.
            Some((id, _)) if id == UNATTRIBUTED => None,
            Some((id, generation)) => generation.parse().ok().map(|g| (id, g)),
            None => self.0.get(selector).map(|g| (selector, *g)),
        }
    }

    /// Whether a `keys=` selector names the row: the lifetime `lifetime_of` answers, or every row of the
    /// reserved id for a bare `-`, whatever its generation.
    #[cfg(any(test, feature = "test-support"))]
    pub fn selects(&self, selector: &str, row: &RollupRow) -> bool {
        // The reserved id has no lifetime: what the router never attributed is one group whatever the
        // generation column says.
        if selector == UNATTRIBUTED {
            return row.key_id == UNATTRIBUTED;
        }
        self.lifetime_of(selector)
            .is_some_and(|(id, generation)| row.key_id == id && row.key_generation == generation)
    }
}

/// How a read files its rows into groups: the dimension, the live keys the key dimension reads a row's generation
/// against, and the patterns that name the agent groups.
#[derive(Clone, Copy)]
struct Grouping<'a> {
    agent_groups: &'a [String],
    by: GroupBy,
    live: &'a LiveKeys,
}

impl Grouping<'_> {
    /// The group a row falls in.
    fn group_of(&self, row: &RollupRow) -> String {
        match self.by {
            GroupBy::Account => row.account_id.clone(),
            GroupBy::All => "all".into(),
            GroupBy::Classifier => row.classifier.clone(),
            GroupBy::Client => row.client.clone(),
            GroupBy::Effort => row.effort.clone(),
            GroupBy::Key => self.live.key_of(row),
            GroupBy::Kind => row.kind.clone(),
            GroupBy::Model => row.canonical_model.clone(),
            GroupBy::Pool => row.pool_id.clone(),
            GroupBy::RequestClass => row.request_class.clone(),
            GroupBy::Speed => row.speed.clone(),
            GroupBy::UserAgent => {
                if self.agent_groups.is_empty() {
                    return row.user_agent.clone();
                }
                self.agent_groups
                    .iter()
                    .find(|pattern| crate::pattern::matches(pattern, &row.user_agent))
                    .cloned()
                    .unwrap_or_else(|| OTHER_AGENTS.into())
            }
        }
    }

    /// A group's answered row under its label, the key dimension's row naming the holder its key names, for a reader
    /// that prints the holder's creation in its own zone.
    fn row_of(&self, key: &str, group: GroupSum) -> GroupRow {
        let mut row = group_row(key, group, label_of(key, self.by));
        if self.by == GroupBy::Key {
            let (key_id, key_created_at) = holder_of(key);
            row.key_id = Some(key_id);
            row.key_created_at = key_created_at;
        }
        row
    }
}

/// The label of a group: the group key itself, `none` for the classifier grouping's reserved id, the requests with no
/// classifier call, as the Requests facet names them, `unattributed` for the reserved id under every other dimension,
/// and "no model" for the model grouping's empty key, the requests the router rejected before routing. Each of these
/// groups keeps its key, so a filter on it keeps working. Under the key dimension, the live generation reads its id
/// and every generation no live key holds, generation 0 included, reads `<id> (deleted)`. Two earlier holders of one id
/// share the label, and `holder_of` answers each one's creation instant for a reader to print in its own zone.
fn label_of(key: &str, by: GroupBy) -> String {
    if by == GroupBy::Key {
        // A key id never carries `@` (the admin's slug rule), so the split is unambiguous.
        if let Some((id, _)) = key.rsplit_once('@') {
            return format!("{id} (deleted)");
        }
    }
    match (key, by) {
        (UNATTRIBUTED, GroupBy::Classifier) => "none".into(),
        (UNATTRIBUTED, _) => "unattributed".into(),
        ("", GroupBy::Model) => "no model".into(),
        _ => key.into(),
    }
}

/// The holder a key group names beside its label, for a reader that prints the creation instant in its own zone: the
/// id, and an earlier holder's generation. The live key and the reserved id carry no generation.
fn holder_of(key: &str) -> (String, Option<i64>) {
    match key.rsplit_once('@') {
        Some((id, generation)) => (id.into(), generation.parse().ok()),
        None => (key.into(), None),
    }
}

/// Whether a row passes the filter's two pattern filters, as the rollup read's `LIKE` terms pass it.
#[cfg(any(test, feature = "test-support"))]
fn passes_patterns(r: &RollupRow, f: &RollupFilter) -> bool {
    (f.user_agents.is_empty()
        || f.user_agents
            .iter()
            .any(|p| crate::pattern::matches(p, &r.user_agent)))
        && (f.clients.is_empty()
            || f.clients
                .iter()
                .any(|p| crate::pattern::matches(p, &r.client)))
}

/// Whether a row passes the filter's funding predicate, read off the key's funding word alone: the key carries the
/// served attempt's funding whole, an api_key account's rows under `billed`, so the registry's current state moves
/// no row. `Billed` and `Plan` are complements, so the two reads partition the rows.
fn passes_funding(r: &RollupRow, f: &RollupFilter) -> bool {
    match f.funding {
        None => true,
        Some(FundingFilter::Billed) => r.funding_kind() != Funding::Plan,
        Some(FundingFilter::Plan) => r.funding_kind() == Funding::Plan,
    }
}

/// The rows the filter's two pattern filters keep, for the unpaged twins `breakdown` and `series`, which read rows
/// held in memory where the paged readers' read binds the patterns in SQL (`RollupFilter::rollup_select`). Probe rows
/// stay among them: whether those count as requests is `probes_counted`, which the sums take, so a probe's cost
/// reaches the group under every filter.
#[cfg(any(test, feature = "test-support"))]
pub fn apply_filter(rows: Vec<RollupRow>, f: &RollupFilter) -> Vec<RollupRow> {
    rows.into_iter().filter(|r| passes_patterns(r, f)).collect()
}

/// One part of a rollup row priced through `price_with_searches` at the row's own key with no tier and the part's
/// instant. Its reader, `shared_figures`, reads its `usd` and `equivalent` and not its `shares`, since the shares a
/// route answers come from `ShareSums::add` where the read's groups each hold one account's rows. So the key carries no
/// tier, as `price_group`'s does, and `price_row` prices no share window.
fn priced(
    row: &RollupRow,
    part: Part,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Priced {
    let key = RowKey {
        tier: None,
        ..row.price_key(part.at, now)
    };
    price_with_searches(prices, costs, &key, part.counts.usage, part.counts.searches)
}

/// A part's figures as `price_row` answers them at `key`, with the fee of its `searches` web searches on their split
/// at the revision in force at the key's instant, the one that priced its tokens. A part whose model that revision
/// lacks has no split and so takes no fee.
fn price_with_searches(
    prices: &PriceRevisions,
    costs: &PlanTables,
    key: &RowKey<'_>,
    usage: PinUsage,
    searches: u64,
) -> Priced {
    let mut priced = price_row(prices, costs, key, usage);
    priced.usd = prices
        .in_force(key.at)
        .with_web_search(priced.usd, searches);
    priced
}

fn cost_split_json(usd: &CostSplit, thinking: f64) -> CostSplitJson {
    CostSplitJson {
        cache_read: usd.cache_read_usd,
        cache_write: usd.cache_write_usd,
        cache_write_1h: usd.cache_write_1h_usd,
        cache_write_5m: usd.cache_write_5m_usd,
        input: usd.input_usd,
        output: usd.output_usd,
        thinking,
        web_search: usd.web_search_usd,
    }
}

fn group_row(key: &str, group: GroupSum, label: String) -> GroupRow {
    let GroupSum {
        sum,
        probes,
        probe_counts,
        dollars,
        shares,
        plan,
        ..
    } = group;
    let cost_shares = shares.map(ShareSums::finish);
    let equivalent = plan.equivalent.finish(plan.split);
    let mut reasons = sum.cache_miss_reasons;
    let expired = reasons.remove(EXPIRED_BETWEEN_TURNS).unwrap_or(0);
    // The attention item's and the overview's count, which no group answers and Misses by reason must not draw.
    reasons.remove(EXPIRED_BETWEEN_TURNS_UNRELEASED);
    let mut reason_hits = BTreeMap::new();
    reasons.retain(|key, count| match key.strip_suffix(HIT_SUFFIX) {
        Some(reason) => {
            reason_hits.insert(reason.to_string(), *count);
            false
        }
        None => true,
    });
    let mut dropped = sum.input_transformations;
    let dropped_moved = dropped.remove(TRANSFORMATIONS_MOVED).unwrap_or(0);
    let dropped_none = dropped.remove(TRANSFORMATIONS_NONE).unwrap_or(0);
    let dropped_reported = dropped.remove(TRANSFORMATIONS_REPORTED).unwrap_or(0);
    GroupRow {
        key: key.into(),
        label,
        key_id: None,
        key_created_at: None,
        requests: sum.requests,
        succeeded: sum.succeeded,
        rate_limited: sum.rate_limited,
        failed: sum.failed,
        client_canceled: sum.client_canceled,
        exhausted: sum.exhausted,
        rejected: sum.rejected,
        attempts: sum.attempts,
        failovers: sum.failovers,
        incomplete: sum.incomplete,
        cache_hits: sum.cache_hits,
        cache_misses: sum.cache_misses,
        uncached: sum.uncached_requests,
        uncacheable: sum.uncacheable,
        expired_between_turns: expired,
        tokens: TokenSplit {
            cache_read: sum.cache_read_tokens,
            cache_write_1h: sum.cache_write_1h_tokens,
            cache_write_5m: sum.cache_write_5m_tokens,
            output: sum.output_tokens,
            thinking: sum.thinking_tokens,
            uncached_input: sum.input_tokens,
            web_fetch: sum.web_fetch_requests,
            web_search: sum.web_search_requests,
        },
        cost: cost_split_json(&dollars.usd, dollars.thinking_usd),
        cost_usd: dollars.usd.total(),
        errors: sum.errors,
        refused: sum.refusals.values().sum(),
        refusals: sum.refusals,
        cache_miss_reasons: reasons,
        cache_miss_reason_hits: reason_hits,
        input_transformations: dropped,
        input_transformations_moved: dropped_moved,
        input_transformations_none: dropped_none,
        input_transformations_reported: dropped_reported,
        histograms: Histograms {
            duration_ms: sum.duration_hist.buckets(),
            output_tps: sum.output_tps_hist.buckets(),
            ttfb_ms: sum.ttfb_hist.buckets(),
            ttft_ms: sum.ttfc_hist.buckets(),
        },
        percentiles: Percentiles {
            duration_ms: Quartet::of(&sum.duration_hist),
            output_tps: Quartet::of(&sum.output_tps_hist),
            ttfb_ms: Quartet::of(&sum.ttfb_hist),
            ttft_ms: Quartet::of(&sum.ttfc_hist),
        },
        kept_warm: KeptWarm {
            requests: sum.kept_warm_requests,
            tokens_5m: sum.kept_warm_5m_tokens,
            tokens_1h: sum.kept_warm_1h_tokens,
            plan_requests: plan.kept_warm_requests,
            plan_tokens_5m: plan.kept_warm_5m_tokens,
            plan_tokens_1h: plan.kept_warm_1h_tokens,
        },
        probes: probe_counts,
        // From the probe rows: what the cache cost to keep warm is not a request the filter can drop.
        probe_cost_usd: dollars.probe_usd,
        wasted_probes: probes.wasted_probes,
        wasted_probe_usd: dollars.wasted_usd,
        wasted_probe_reasons: probes.wasted_probe_reasons,
        cost_shares,
        plan_requests: plan.requests,
        plan_output_tokens: plan.output_tokens,
        unserved_requests: plan.unserved_requests,
        cost_equivalent: equivalent.cost,
        cache_equivalent: equivalent.cache,
        probe_equivalent: equivalent.probe,
        saving_usd: dollars.saving_usd,
        saving_equivalent: equivalent.saving,
        billed_usd: dollars.billed.total(),
        billed: cost_split_json(&dollars.billed, dollars.billed_thinking_usd),
        equivalent_split: equivalent.split,
    }
}

/// The five equivalent members of a `GroupRow`, folded from a group's `EquivalentSums` and its split.
struct GroupEquivalent {
    cost: Option<f64>,
    cache: Option<CacheEquivalent>,
    probe: Option<ProbeEquivalent>,
    saving: Option<f64>,
    split: Option<IndexMap<&'static str, f64>>,
}

/// A group's shares summed row by row as the rows arrive: the summed keys of `GroupSum` blank the account, the model
/// and the hour a figure is priced from, so the figures fold here from the incoming row. Keyed by window in the order
/// the rows introduced them.
#[derive(Default)]
struct ShareSums {
    cost: IndexMap<&'static str, Latch>,
}

impl ShareSums {
    /// Folds one plan-funded row's shares in, as `Priced::plan_shares` answered them at the row's own key: its hour,
    /// its tier and the regime its `client` names, so a group that mixes clients prices each row under its own.
    fn add(&mut self, shares: WindowShares) {
        for (window, share) in shares {
            self.cost
                .entry(window)
                .or_insert(Latch::Sum(0.0))
                .add(share);
        }
    }

    /// A window a row a known tier holds could not be priced on is absent from the answered map, as `price_usage`
    /// nulls a bucket's, so a partial sum never reads as the share.
    fn finish(self) -> IndexMap<&'static str, f64> {
        self.cost
            .into_iter()
            .filter_map(|(w, s)| s.figure().map(|sum| (w, sum)))
            .collect()
    }
}

/// A group's plan-funded side in the Pro-week figure, summed row by row as `ShareSums` sums the shares: every row it
/// takes is a plan row, as `PlanSums` folds them.
#[derive(Default)]
struct EquivalentSums {
    cost: EquivalentSum,
    cache_read: EquivalentSum,
    cache_write: EquivalentSum,
    probe_cost: EquivalentSum,
    /// The wasted probes' own counts. A settlement files under the funding its probe's own row took, so an overage
    /// probe's waste files under `overage` and never reaches the plan's figure.
    wasted: EquivalentSum,
    /// The kept-warm counts' saving, the write they avoided less the read they paid, both halves priced under the one
    /// model and hour.
    saving: EquivalentSum,
}

impl EquivalentSums {
    /// Folds the figures of one plan row that no request row splits, its wasted counts and its kept-warm counts, each
    /// priced through `price` at the row's hour's end. A credit keys its request's user agent and client under no
    /// effort and no class, so one whose request sent neither lands on that request's own row, and its saving joins
    /// whatever the row's parts.
    fn add_row(&mut self, row: &RollupRow, price: impl Fn(PinUsage) -> Option<f64>) {
        if row.kind == Kind::Probe.as_str() {
            let wasted = row.wasted_usage();
            if tokens_of(wasted) > 0 {
                self.wasted.add(price(wasted), tokens_of(wasted));
            }
        }
        let kept = row.kept_warm_usage();
        if tokens_of(kept) > 0 {
            let (read, write) = cache_parts(kept);
            let (read, write) = (price(read), price(write));
            self.saving.add(
                read.zip(write).map(|(read, write)| write - read),
                tokens_of(kept),
            );
        }
    }

    /// Folds one part of a plan row in, its `usage` at `whole`, the figure `price_row` answered on the part's counts,
    /// so only the part's cache halves are priced again, through `price`. Answers the cache halves' figures where it
    /// priced them, for a counted part with tokens.
    fn add_priced(
        &mut self,
        row: &RollupRow,
        usage: PinUsage,
        counted: bool,
        whole: Option<f64>,
        price: impl Fn(PinUsage) -> Option<f64>,
    ) -> Option<CacheHalves> {
        // A failed request books a row with no token and an accounting row carries the wasted counts alone: such a row
        // charged nothing and leaves the sums as they stand.
        let tokens = tokens_of(usage);
        if tokens == 0 {
            return None;
        }
        let halves = counted.then(|| {
            self.cost.add(whole, tokens);
            let (read, write) = cache_parts(usage);
            let halves = (price(read), price(write));
            // Both halves read the one model, so a row that priced nothing latches both, whatever tokens each carries.
            self.cache_read.add(halves.0, tokens);
            self.cache_write.add(halves.1, tokens);
            halves
        });
        if row.kind == Kind::Probe.as_str() {
            self.probe_cost.add(whole, tokens);
        }
        halves
    }

    fn finish(self, split: SplitSum) -> GroupEquivalent {
        // The wasted part rides its probe cost: a wasted count that priced nothing leaves the pair `None`, as a cost
        // that did.
        let probe = self
            .probe_cost
            .figure()
            .zip(self.wasted.figure())
            .map(|(cost, wasted)| ProbeEquivalent { cost, wasted });
        GroupEquivalent {
            cost: self.cost.figure(),
            cache: self
                .cache_read
                .figure()
                .zip(self.cache_write.figure())
                .map(|(read, write)| CacheEquivalent { read, write }),
            probe,
            saving: self.saving.figure(),
            split: split.finish(),
        }
    }
}

/// A plan row's cache read and cache write halves in the Pro-week figure, as `EquivalentSums` priced them.
type CacheHalves = (Option<f64>, Option<f64>);

/// The keys of the plan rows' Pro-week split, in the order `SplitSum::add` prices its parts and the split answers them.
const SPLIT_KEYS: [&str; 7] = [
    "input",
    "cache_read",
    "cache_write",
    "output",
    "cache_write_5m",
    "cache_write_1h",
    "thinking",
];

/// The plan rows' Pro-week figure by token kind, latched as the figure is: a row that priced nothing leaves the split
/// `None`, as it leaves `cost_equivalent`.
#[derive(Default)]
struct SplitSum {
    /// One sum per key of `SPLIT_KEYS`.
    parts: [f64; 7],
    unpriced: bool,
}

impl SplitSum {
    /// The cache read and the summed write are the halves `EquivalentSums` priced for the row through the same `week`,
    /// so the input, the output and the write's two lifetimes are priced here, and the `thinking` part is the share of
    /// the output part that `thinking_share` answers.
    fn add(
        &mut self,
        usage: PinUsage,
        thinking: u64,
        (read_part, write_part): CacheHalves,
        week: impl Fn(PinUsage) -> Option<f64>,
    ) {
        let output = week(PinUsage {
            output: usage.output,
            ..PinUsage::default()
        });
        let parts = [
            week(PinUsage {
                input: usage.input,
                ..PinUsage::default()
            }),
            read_part,
            write_part,
            output,
            week(PinUsage {
                write_5m: usage.write_5m,
                ..PinUsage::default()
            }),
            week(PinUsage {
                write_1h: usage.write_1h,
                ..PinUsage::default()
            }),
            output.map(|output| thinking_share(output, thinking, usage.output)),
        ];
        let mut priced = [0.0; 7];
        for (slot, part) in priced.iter_mut().zip(parts) {
            let Some(part) = part else {
                self.unpriced = true;
                return;
            };
            *slot = part;
        }
        for (sum, part) in self.parts.iter_mut().zip(priced) {
            *sum += part;
        }
    }

    fn finish(self) -> Option<IndexMap<&'static str, f64>> {
        (!self.unpriced).then(|| SPLIT_KEYS.into_iter().zip(self.parts).collect())
    }
}

/// The thinking share of a part: its output figure times its thinking tokens over its output tokens, and 0 where the
/// part counts no output, since the thinking tokens lie among the output ones. One part prices its output at one cell,
/// so the share is exact.
fn thinking_share(output_figure: f64, thinking: u64, output: u64) -> f64 {
    if output == 0 {
        0.0
    } else {
        output_figure * thinking as f64 / output as f64
    }
}

/// A group's plan-funded side under every grouping: the counts the shares and the figure are summed over, the
/// Pro-week figure and its split by token kind, and the kept-warm credits the plan served.
#[derive(Default)]
struct PlanSums {
    requests: u64,
    output_tokens: u64,
    unserved_requests: u64,
    equivalent: EquivalentSums,
    split: SplitSum,
    kept_warm_requests: u64,
    kept_warm_5m_tokens: u64,
    kept_warm_1h_tokens: u64,
}

impl PlanSums {
    /// Folds what one plan-funded row adds once, whatever its parts: its counts and its kept-warm credits when
    /// `counted`, as the request dollars take the row, and the wasted and kept-warm figures `EquivalentSums::add_row`
    /// prices at `key`, its hour's end.
    fn add_row(&mut self, row: &RollupRow, key: &RowKey<'_>, costs: &PlanTables, counted: bool) {
        if counted {
            self.requests += row.requests;
            if row.account_id == UNATTRIBUTED {
                self.unserved_requests += row.requests;
            }
            self.output_tokens += row.output_tokens;
            // The summed rows `group_row` reads key no funding, so the plan-served credits fold here per row, under the
            // gate the group's `kept_warm` counts take.
            self.kept_warm_requests += row.kept_warm_requests;
            self.kept_warm_5m_tokens += row.kept_warm_5m_tokens;
            self.kept_warm_1h_tokens += row.kept_warm_1h_tokens;
        }
        self.equivalent
            .add_row(row, |usage| price_equivalent_at(costs, key, usage));
    }

    /// Folds one part of a plan-funded row in: its split when `counted`, and its figure as `EquivalentSums` folds it
    /// from the one `price_row` answered on the part's `usage` at `key`, against the anchor row in force at the key's
    /// `now`.
    fn add(
        &mut self,
        row: &RollupRow,
        part: Part,
        key: &RowKey<'_>,
        priced: Priced,
        costs: &PlanTables,
        counted: bool,
    ) {
        // Each part prices through `price_equivalent_at` at the row's key, whose classifier rule reads a free call's
        // every part at zero, so a model the cost model cannot price marks nothing unpriced for a charge of nothing.
        let price = |usage: PinUsage| price_equivalent_at(costs, key, usage);
        let halves =
            self.equivalent
                .add_priced(row, part.counts.usage, counted, priced.equivalent, price);
        // The halves are priced for a counted part with tokens alone, the parts the split takes.
        if let Some(halves) = halves {
            self.split
                .add(part.counts.usage, part.counts.thinking, halves, price);
        }
    }
}

/// The five counts summed, the guard every reader keeps before it prices a usage.
fn tokens_of(usage: PinUsage) -> u64 {
    usage.input + usage.cache_read + usage.write_5m + usage.write_1h + usage.output
}

/// The cache read part of `usage` and its write part over both lifetimes, the halves the Pro-week folds price apart.
fn cache_parts(usage: PinUsage) -> (PinUsage, PinUsage) {
    (
        PinUsage {
            cache_read: usage.cache_read,
            ..PinUsage::default()
        },
        PinUsage {
            write_5m: usage.write_5m,
            write_1h: usage.write_1h,
            ..PinUsage::default()
        },
    )
}

/// A group's dollars, each row priced at its own key as it joins: the split of the counted rows and of the billed probe
/// rows, the billed rows' part of it, the probe rows' total, the wasted counts' total and the kept-warm counts' saving.
#[derive(Default)]
struct GroupDollars {
    usd: CostSplit,
    /// The share of `usd.output_usd` that the thinking tokens cost, at the output cell.
    thinking_usd: f64,
    billed: CostSplit,
    /// The share of `billed.output_usd` that the thinking tokens cost.
    billed_thinking_usd: f64,
    probe_usd: f64,
    wasted_usd: f64,
    saving_usd: f64,
}

/// One group's running sums. Rows join one at a time, so a paged read folds each page in as it arrives.
#[derive(Default)]
struct GroupSum {
    /// The request side, which a probe row joins only when probes count as requests.
    sum: RollupRow,
    /// The probe rows on their own, which the wasted probes read.
    probes: RollupRow,
    /// The probe rows' counts, folded per row, since the plan-served count reads each row's funding.
    probe_counts: ProbeCounts,
    dollars: GroupDollars,
    /// Whether a non-probe row ever joined: a keepalive credit carries a real kind but never adds to `requests`.
    saw_non_probe: bool,
    /// The shares, where the read's groups each hold one account's rows and a row of the group recorded a tier.
    shares: Option<ShareSums>,
    plan: PlanSums,
}

/// What one read folds every row under: the grouping, whether probes count as requests, whether the groups answer
/// their shares, and the tables and instant every row prices at. Built once per read.
struct GroupRead<'a> {
    costs: &'a PlanTables,
    grouping: Grouping<'a>,
    now: i64,
    prices: &'a PriceRevisions,
    probes_counted: bool,
    /// Whether each group holds one account's rows, the one place a read answers the shares.
    shares: bool,
}

impl<'a> GroupRead<'a> {
    /// The read of a paged reader, whose `filter` decides its agent groups, its probe counting and its shares.
    fn paged(
        filter: &'a RollupFilter,
        live: &'a LiveKeys,
        by: GroupBy,
        prices: &'a PriceRevisions,
        costs: &'a PlanTables,
        now: i64,
    ) -> GroupRead<'a> {
        GroupRead {
            costs,
            grouping: Grouping {
                agent_groups: &filter.user_agent_groups,
                by,
                live,
            },
            now,
            prices,
            probes_counted: filter.probes_counted(),
            shares: holds_one_account(by, &filter.accounts),
        }
    }
}

#[derive(Default)]
struct GroupSums(BTreeMap<String, GroupSum>);

impl GroupSums {
    /// Folds one stored row in: its counts, its histograms, its maps and the figures of its wasted and kept-warm counts
    /// once, at its hour's end, and its dollars, its shares and its Pro-week figure once per part, as `row_parts`
    /// answers them on `sides`.
    fn add(&mut self, read: &GroupRead<'_>, row: &RollupRow, sides: &Sides) {
        let GroupRead {
            costs,
            grouping,
            now,
            prices,
            probes_counted,
            shares,
        } = *read;
        let key = grouping.group_of(row);
        let entry = self.0.entry(key).or_default();
        // The parts `PlanSums` prices take no tier, since a tier would price share windows nothing reads.
        let end_key = RowKey {
            tier: None,
            ..row.price_key(last_millisecond(row.hour), now)
        };
        let plan = end_key.funding == Funding::Plan;
        let counted = probes_counted || row.kind != Kind::Probe.as_str();
        if row.kind == Kind::Probe.as_str() {
            entry.probes.add(row);
            entry.probe_counts.add_row(row.probe_view());
        } else {
            entry.saw_non_probe = true;
        }
        if counted {
            entry.sum.add(row);
            // A token count reads no cache whatever its body marks, so its row's uncached requests join the class here,
            // where the row's kind is read, the hours folded before the column among them.
            if row.kind == Kind::CountTokens.as_str() {
                entry.sum.uncacheable += row.uncached_requests;
            }
        }
        if tokens_of(row.wasted_usage()) > 0 {
            let wasted = price_usd(prices, &end_key, row.wasted_usage());
            entry.dollars.wasted_usd += wasted.map_or(0.0, |usd| usd.total());
        }
        if tokens_of(row.kept_warm_usage()) > 0 {
            let kept = price_usd(prices, &end_key, row.kept_warm_usage());
            entry.dollars.saving_usd +=
                kept.map_or(0.0, |usd| usd.cache_write_usd - usd.cache_read_usd);
        }
        if plan {
            entry.plan.add_row(row, &end_key, costs, counted);
        }
        // Each row prices under the account tier it recorded. A tier of `UNATTRIBUTED` (a profile not yet read, a row
        // folded before the tier was recorded, an api_key account's row) answers no share.
        if shares && row.tier != UNATTRIBUTED {
            entry.shares.get_or_insert_with(ShareSums::default);
        }
        for part in row_parts(row, sides) {
            let own_key = row.price_key(part.at, now);
            let price_key = RowKey {
                tier: None,
                ..own_key
            };
            // A failed request books a row with no token and an accounting row carries the wasted counts alone, while
            // the cost model refuses a model it has no weight for before it reads the usage: such a row would null a
            // priced window for a charge of nothing.
            let share_row = shares
                && plan
                && own_key.tier.is_some()
                && counted
                && tokens_of(part.counts.usage) > 0;
            // The dollars read no tier and the figure is the same under every tier, so a share row prices once, at its
            // own key.
            let row_priced = price_with_searches(
                prices,
                costs,
                if share_row { &own_key } else { &price_key },
                part.counts.usage,
                part.counts.searches,
            );
            let row_shares = share_row
                .then(|| row_priced.plan_shares(&own_key))
                .flatten();
            let usd = row_priced.usd.clone().unwrap_or_default();
            let thinking_usd = thinking_share(
                usd.output_usd,
                part.counts.thinking,
                part.counts.usage.output,
            );
            if row.kind == Kind::Probe.as_str() {
                entry.dollars.probe_usd += usd.total();
            }
            // A billed probe draws real dollars, so they join the group whatever the flag says, while its request and
            // its tokens follow the flag.
            if counted || !plan {
                entry.dollars.usd.add(&usd);
                entry.dollars.thinking_usd += thinking_usd;
                if !plan {
                    entry.dollars.billed.add(&usd);
                    entry.dollars.billed_thinking_usd += thinking_usd;
                }
            }
            if plan {
                entry
                    .plan
                    .add(row, part, &price_key, row_priced, costs, counted);
            }
            if let (Some(sums), Some(row_shares)) = (entry.shares.as_mut(), row_shares) {
                sums.add(row_shares);
            }
        }
    }

    fn finish(mut self, read: &GroupRead<'_>) -> Vec<GroupRow> {
        let GroupRead {
            grouping,
            probes_counted,
            ..
        } = *read;
        // A group whose rows in the range are all probes never joins the request side under the default filter, so it
        // stays out of a breakdown that does not count probes as requests, unless its billed probes hold dollars above
        // zero: it answers those beside zero requests. A billed probe on a model the price list lacks prices at zero
        // and would answer no figure, so its group stays out. A group with any non-probe row, a keepalive credit
        // included, stays.
        self.0.retain(|_, group| {
            probes_counted || group.saw_non_probe || group.dollars.billed.total() > 0.0
        });
        let mut out: Vec<GroupRow> = self
            .0
            .into_iter()
            .map(|(k, group)| grouping.row_of(&k, group))
            .collect();
        out.sort_by(|a, b| a.label.cmp(&b.label).then(a.key.cmp(&b.key)));
        out
    }
}

#[cfg(any(test, feature = "test-support"))]
fn sum_groups(rows: &[&RollupRow], read: &GroupRead<'_>) -> Vec<GroupRow> {
    let mut sums = GroupSums::default();
    for row in rows {
        sums.add(read, row, &Sides::default());
    }
    sums.finish(read)
}

/// `series_paged` over rows held in memory. With no connection it reads no request row, so it hands `row_parts` no
/// side and prices each row whole at the end of its hour.
#[cfg(any(test, feature = "test-support"))]
#[allow(clippy::too_many_arguments)]
pub fn series(
    rows: &[RollupRow],
    from: i64,
    to: i64,
    bucket_seconds: i64,
    group_by: GroupBy,
    probes_counted: bool,
    live: &LiveKeys,
    agent_groups: &[String],
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Result<Vec<SeriesPoint>, LedgerError> {
    let read = GroupRead {
        costs,
        grouping: Grouping {
            agent_groups,
            by: group_by,
            live,
        },
        now,
        prices,
        probes_counted,
        // The rows come with no filter, so only the account grouping holds one account's rows per group.
        shares: holds_one_account(group_by, &[]),
    };
    let (first, last) = series_edges(from, to, bucket_seconds)?;
    Ok(bucket_starts(first, last, bucket_seconds)
        .map(|at| {
            let in_bucket: Vec<&RollupRow> = rows
                .iter()
                .filter(|r| r.hour >= at && r.hour < at + bucket_seconds)
                .collect();
            SeriesPoint {
                at: at * 1_000,
                groups: sum_groups(&in_bucket, &read),
            }
        })
        .collect())
}

/// `breakdown_paged` over rows held in memory. With no connection it reads no request row, so it hands `row_parts` no
/// side and prices each row whole at the end of its hour.
#[cfg(any(test, feature = "test-support"))]
#[allow(clippy::too_many_arguments)]
pub fn breakdown(
    rows: &[RollupRow],
    group_by: GroupBy,
    probes_counted: bool,
    live: &LiveKeys,
    agent_groups: &[String],
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Vec<GroupRow> {
    let read = GroupRead {
        costs,
        grouping: Grouping {
            agent_groups,
            by: group_by,
            live,
        },
        now,
        prices,
        probes_counted,
        // The rows come with no filter, so only the account grouping holds one account's rows per group.
        shares: holds_one_account(group_by, &[]),
    };
    sum_groups(&rows.iter().collect::<Vec<_>>(), &read)
}

/// The rows of `[from_hour, to_hour)` under `select`, one `PAGE_HOURS` page per read, each handed to `visit` with the
/// sides of its page's boundary hours, in the order one read of the whole range would answer them. A page whose span
/// holds a boundary hour loads those hours' sides and its rows on one snapshot, and a page with none loads no side.
async fn read_pages_with_sides(
    db: &Arc<LedgerDb>,
    select: &RollupSelect,
    prices: &PriceRevisions,
    costs: &CostRevisions,
    from_hour: i64,
    to_hour: i64,
    mut visit: impl FnMut(&RollupRow, &Sides),
) -> Result<(), LedgerError> {
    let select = Arc::new(select.clone());
    let mut page = from_hour;
    while page < to_hour {
        let end = page.saturating_add(PAGE_HOURS * 3_600).min(to_hour);
        let select = Arc::clone(&select);
        let hours = boundary_hours(prices, Some(costs), page, end);
        let (sides, rows) = if hours.is_empty() {
            let rows = db
                .read(move |c| read_rollups(c, page, end, &select))
                .await?;
            (Sides::default(), rows)
        } else {
            let prices = prices.clone();
            db.read_snapshot(move |c| {
                let sides = Sides::load(c, &prices, &hours, None)?;
                Ok((sides, read_rollups(c, page, end, &select)?))
            })
            .await?
        };
        rows.iter().for_each(|row| visit(row, &sides));
        page = end;
    }
    Ok(())
}

/// `series` over `[from, to)` (milliseconds) under `filter`, read through `read_pages_with_sides` and folded into each
/// bucket's group sums as the pages arrive, so a long range holds one page of rows at a time. The groups' shares are
/// answered where each group holds one account's rows, and every row's shares, dollars and Pro-week figure price from
/// its parts on `prices` and `costs`, the figure against the anchor row in force at `now`, the read's instant. The
/// sides of each boundary hour load with the page that holds that hour, on that page's snapshot, so each request of
/// such an hour prices at the entries in force when it arrived.
#[allow(clippy::too_many_arguments)]
pub async fn series_paged(
    db: &Arc<LedgerDb>,
    filter: &RollupFilter,
    live: &LiveKeys,
    from: i64,
    to: i64,
    bucket_seconds: i64,
    group_by: GroupBy,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Result<Vec<SeriesPoint>, LedgerError> {
    let (first, last) = series_edges(from, to, bucket_seconds)?;
    let starts: Vec<i64> = bucket_starts(first, last, bucket_seconds).collect();
    let mut buckets: Vec<GroupSums> = starts.iter().map(|_| GroupSums::default()).collect();
    let read = GroupRead::paged(filter, live, group_by, prices, costs, now);
    if let Some(select) = filter.rollup_select(live) {
        read_pages_with_sides(
            db,
            &select,
            prices,
            &costs.revisions,
            hour_of(from),
            last,
            |row, sides| {
                if !passes_funding(row, filter) {
                    return;
                }
                if let Some(sums) = bucket_slot(&mut buckets, first, bucket_seconds, row.hour) {
                    sums.add(&read, row, sides);
                }
            },
        )
        .await?;
    }
    Ok(starts
        .into_iter()
        .zip(buckets)
        .map(|(at, sums)| SeriesPoint {
            at: at * 1_000,
            groups: sums.finish(&read),
        })
        .collect())
}

/// The instant in Unix milliseconds from which each hour's reported count of input transformations is whole, none
/// until the ledger first holds an hour with one. The handle keeps the first instant a read finds.
pub async fn transformations_reported_from(db: &Arc<LedgerDb>) -> Result<Option<i64>, LedgerError> {
    if let Some(at) = db.reported_from.get() {
        return Ok(Some(*at));
    }
    let at = db
        .read(|c| crate::refold::read_meta(c, TRANSFORMATIONS_REPORTED_FROM))
        .await?;
    if let Some(at) = at {
        // A read beside this one can store first, and it found the same instant.
        let _ = db.reported_from.set(at);
    }
    Ok(at)
}

/// `breakdown` over `[from, to)` (milliseconds) under `filter`, read through `read_pages_with_sides` and folded into
/// the group sums as the pages arrive. The groups' shares are answered where each group holds one account's rows, and
/// every row's shares, dollars and Pro-week figure price from its parts on `prices` and `costs`, the figure against
/// the anchor row in force at `now`, the read's instant. The sides of each boundary hour load with the page that holds
/// that hour, on that page's snapshot, so each request of such an hour prices at the entries in force when it arrived.
#[allow(clippy::too_many_arguments)]
pub async fn breakdown_paged(
    db: &Arc<LedgerDb>,
    filter: &RollupFilter,
    live: &LiveKeys,
    from: i64,
    to: i64,
    group_by: GroupBy,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Result<Vec<GroupRow>, LedgerError> {
    let mut sums = GroupSums::default();
    let read = GroupRead::paged(filter, live, group_by, prices, costs, now);
    if let Some(select) = filter.rollup_select(live) {
        read_pages_with_sides(
            db,
            &select,
            prices,
            &costs.revisions,
            hour_of(from),
            hour_ceil(to),
            |row, sides| {
                if passes_funding(row, filter) {
                    sums.add(&read, row, sides);
                }
            },
        )
        .await?;
    }
    Ok(sums.finish(&read))
}

#[derive(Clone, Debug, Serialize)]
pub struct HourPoint {
    pub at: i64,
    pub cost: f64,
    pub errors: u64,
    pub refused: u64,
    pub requests: u64,
    pub tokens: u64,
    /// The billed rows' dollars of the hour, a part of `cost`.
    pub billed: f64,
    /// The plan rows of the hour as the Pro-week figure, `None` where a plan row with tokens priced nothing.
    pub equivalent: Option<f64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Dashboard {
    pub requests_24h: u64,
    pub tokens_24h: u64,
    pub tokens_cached_24h: u64,
    pub cost_24h: f64,
    /// The requests that did not succeed, the ones a client canceled left out, over the requests. The refused requests
    /// are in neither, since the fold never counted them.
    pub error_rate_24h: Option<f64>,
    /// The most frequent error code of the window.
    pub top_error_code: Option<String>,
    /// The requests the router refused before any account was asked over the window, not in `requests_24h`.
    pub refused_24h: u64,
    /// The most frequent code of the window's refusals, `None` with none.
    pub top_refusal_code: Option<String>,
    pub hourly: Vec<HourPoint>,
    /// The billed rows' dollars of the day, a part of `cost_24h`.
    pub billed_24h: f64,
    /// The plan rows of the day as the Pro-week figure, `None` where a plan row with tokens priced nothing.
    pub equivalent_24h: Option<f64>,
}

/// The dashboard's day on `conn`, the rollups of the hours `trailing_day_hours` spans (the 24 whole hours before the
/// current hour and the current hour so far) folded hour by hour, each row's dollars and Pro-week figure priced from
/// its parts, the figure against the anchor row in force at `now`. One read holds the whole day, so the dashboard's
/// poll holds the reader once, and the sides of the day's boundary hours load in it ahead of the rows. Whoever calls
/// it, it reads the sides of a boundary hour and the hour's stored rows on one state of the ledger, and it opens a read
/// transaction of its own where the caller's connection holds none.
pub fn dashboard_on(
    conn: &Connection,
    now: i64,
    prices: &PriceRevisions,
    costs: &PlanTables,
) -> Result<Dashboard, LedgerError> {
    on_one_snapshot(conn, |conn| {
        let (from_hour, to_hour) = trailing_day_hours(now);
        let sides = Sides::on(conn, prices, Some(&costs.revisions), from_hour, to_hour)?;
        let fold = TrafficFold::new(from_hour, to_hour, 3_600, prices, costs, now, sides)?;
        let mut buckets = fold.zero.clone();
        let mut refused = vec![0_u64; buckets.len()];
        let mut errors: BTreeMap<String, u64> = BTreeMap::new();
        let mut refusals: BTreeMap<String, u64> = BTreeMap::new();
        let mut tokens_cached = 0;
        let select = RollupSelect {
            exclude_plan_probes: true,
            ..RollupSelect::default()
        };
        visit_rollups(conn, from_hour, to_hour, &select, |r| {
            fold.add(&mut buckets, &r);
            // A probe is the router's own traffic, so the day reads a billed probe's dollars, which `fold.add` took,
            // and nothing else of it.
            if r.kind == Kind::Probe.as_str() {
                return;
            }
            if let Some(slot) = bucket_slot(&mut refused, from_hour, 3_600, r.hour) {
                *slot += r.refusals.values().sum::<u64>();
            }
            add_counts(&mut errors, &r.errors);
            add_counts(&mut refusals, &r.refusals);
            tokens_cached += r.cache_read_tokens;
        })?;
        let hourly: Vec<HourPoint> = buckets
            .into_iter()
            .zip(refused)
            .map(|(bucket, refused)| HourPoint {
                at: bucket.at,
                cost: bucket.cost_usd,
                errors: bucket.failed,
                refused,
                requests: bucket.requests,
                tokens: bucket.tokens,
                billed: bucket.billed_usd,
                equivalent: bucket.equivalent,
            })
            .collect();
        let requests: u64 = hourly.iter().map(|h| h.requests).sum();
        let failed: u64 = hourly.iter().map(|h| h.errors).sum();
        Ok(Dashboard {
            requests_24h: requests,
            tokens_24h: hourly.iter().map(|h| h.tokens).sum(),
            tokens_cached_24h: tokens_cached,
            cost_24h: hourly.iter().map(|h| h.cost).sum(),
            error_rate_24h: (requests > 0).then(|| failed as f64 / requests as f64),
            top_error_code: errors
                .iter()
                .max_by_key(|(_, n)| **n)
                .map(|(c, _)| c.clone()),
            refused_24h: refusals.values().sum(),
            top_refusal_code: refusals
                .iter()
                .max_by_key(|(_, n)| **n)
                .map(|(c, _)| c.clone()),
            billed_24h: hourly.iter().map(|h| h.billed).sum(),
            equivalent_24h: hourly
                .iter()
                .try_fold(0.0, |day, h| Some(day + h.equivalent?)),
            hourly,
        })
    })
}

/// The accounts of `quota_samples`, by a skip over an index that leads with the account: one seek per account where
/// `DISTINCT` would walk every stored sample. The recursion's last row is the `NULL` that ends it, which every reader
/// filters out.
macro_rules! quota_accounts_cte {
    () => {
        "WITH RECURSIVE \
           accounts(account_id) AS ( \
             SELECT MIN(account_id) FROM quota_samples \
             UNION ALL \
             SELECT (SELECT MIN(q.account_id) FROM quota_samples q WHERE q.account_id > accounts.account_id) \
               FROM accounts WHERE accounts.account_id IS NOT NULL)"
    };
}
pub(crate) use quota_accounts_cte;

/// `quota_accounts_cte!` and each account's windows, by a skip over the account index's second column: one seek per
/// window rather than a walk of the table. Each read that uses the macro names the account index with `INDEXED BY`, so
/// the index on `bucket` leaves its plan alone. The windows' recursion ends on a `NULL` too, which every reader filters
/// out.
macro_rules! quota_account_windows_cte {
    () => {
        concat!(
            quota_accounts_cte!(),
            ", \
           windows(account_id, window) AS ( \
             SELECT account_id, (SELECT MIN(q.window) FROM quota_samples q WHERE q.account_id = accounts.account_id) \
               FROM accounts WHERE accounts.account_id IS NOT NULL \
             UNION ALL \
             SELECT account_id, (SELECT MIN(q.window) FROM quota_samples q \
                                  WHERE q.account_id = windows.account_id AND q.window > windows.window) \
               FROM windows WHERE windows.window IS NOT NULL)"
        )
    };
}

/// The newest sample of the last day per account and window. Binds `?1`, the day's first bucket. The seek names the
/// account index, since the primary key leads with the account too but ranges over the bucket before the window.
const LATEST_QUOTA_SQL: &str = concat!(
    quota_account_windows_cte!(),
    " SELECT q.account_id, q.bucket, q.window, q.utilization, q.reset_at, q.source, q.observed_at \
        FROM windows w \
        JOIN quota_samples q ON q.rowid = ( \
          SELECT s.rowid FROM quota_samples s INDEXED BY quota_samples_account \
           WHERE s.account_id = w.account_id AND s.window = w.window AND s.bucket >= ?1 \
           ORDER BY s.bucket DESC LIMIT 1) \
       WHERE w.window IS NOT NULL \
       ORDER BY q.account_id, q.window"
);

pub fn latest_quota(conn: &Connection, now: i64) -> Result<Vec<QuotaSampleRecord>, LedgerError> {
    let since = now / 1_000 - 86_400;
    let mut stmt = conn.prepare(LATEST_QUOTA_SQL)?;
    let rows = stmt.query_map(params![since], row_to_quota_sample)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The last quota sample of one account's window inside one hour, with the highest utilization of the hour's samples of
/// the window, as `GET /admin/analytics/accounts` reads them. `observed_at` is the sample's own instant
/// (`quota_samples.observed_at`, Unix milliseconds), which the lead and the wire's `sampled_at` read, since `bucket` is
/// the 300-second floor the sampler files the row under.
#[derive(Clone, Debug, PartialEq)]
pub struct HourlyWindowSample {
    pub account_id: String,
    /// The hour the bucket falls in, in seconds, floored as `hour_of` floors an instant.
    pub hour: i64,
    pub window: String,
    pub bucket: i64,
    pub observed_at: i64,
    pub utilization: Option<f64>,
    pub reset_at: Option<i64>,
    /// The highest utilization among the hour's samples of the window, which the hour's peak reads. Null where none of
    /// them carried one, as in an hour whose one sample reported the reset alone.
    pub utilization_max: Option<f64>,
}

/// The hour of `q.bucket` in seconds. SQLite's `/` truncates toward zero, so the hour is floored through a modulus kept
/// positive, the hour `hour_of` files a bucket before the epoch under.
macro_rules! hour_floor {
    () => {
        "(q.bucket - (((q.bucket % 3600) + 3600) % 3600))"
    };
}

/// Binds `?1` and `?2`, the range, and `?3` and `?4`, the hour floor of `?1` and the hour ceiling of `?2`. The
/// ranking and the highest read the whole hours, so a sample of the range is the last of its hour against the hour's
/// samples outside the range too, and the highest is the hour's own.
const HOURLY_WINDOW_SAMPLES_SQL: &str = concat!(
    quota_account_windows_cte!(),
    ", ranked AS ( \
         SELECT q.account_id, q.window, q.bucket, q.observed_at, q.utilization, q.reset_at, ",
    hour_floor!(),
    " AS hour, ROW_NUMBER() OVER (PARTITION BY q.account_id, q.window, ",
    hour_floor!(),
    " ORDER BY q.bucket DESC) AS nth, MAX(q.utilization) OVER (PARTITION BY q.account_id, q.window, ",
    hour_floor!(),
    ") AS utilization_max \
           FROM windows w JOIN quota_samples q INDEXED BY quota_samples_account \
             ON q.account_id = w.account_id AND q.window = w.window \
          WHERE w.window IS NOT NULL AND q.bucket >= ?3 AND q.bucket < ?4) \
     SELECT account_id, hour, window, bucket, observed_at, utilization, reset_at, utilization_max \
       FROM ranked WHERE nth = 1 AND bucket >= ?1 AND bucket < ?2 \
      ORDER BY account_id, hour, window"
);

/// Every account's last sample per window and hour over `[from, to)` in Unix seconds, with the highest utilization of
/// the hour's samples of the window beside it, ordered by account, hour, window.
pub fn hourly_window_samples(
    conn: &Connection,
    from: i64,
    to: i64,
) -> Result<Vec<HourlyWindowSample>, LedgerError> {
    let (first_hour, past_hour) = (hour_of(from * 1_000), hour_ceil(to * 1_000));
    let mut stmt = conn.prepare(HOURLY_WINDOW_SAMPLES_SQL)?;
    let rows = stmt.query_map(params![from, to, first_hour, past_hour], |r| {
        Ok(HourlyWindowSample {
            account_id: r.get(0)?,
            hour: r.get(1)?,
            window: r.get(2)?,
            bucket: r.get(3)?,
            observed_at: r.get(4)?,
            utilization: r.get(5)?,
            reset_at: r.get(6)?,
            utilization_max: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The accounts of `extra_usage_samples`, by the same skip over its primary key, which leads with the account. The
/// recursion's last row is the `NULL` that ends it, which every reader filters out.
macro_rules! extra_usage_accounts_cte {
    () => {
        "WITH RECURSIVE \
           accounts(account_id) AS ( \
             SELECT MIN(account_id) FROM extra_usage_samples \
             UNION ALL \
             SELECT (SELECT MIN(e.account_id) FROM extra_usage_samples e WHERE e.account_id > accounts.account_id) \
               FROM accounts WHERE accounts.account_id IS NOT NULL)"
    };
}

/// The newest row of the last day per account, `$filter` narrowing the rows the newest is taken from and `$rank`
/// breaking a tie inside the newest bucket. Binds `?1`, the day's first bucket.
macro_rules! latest_extra_usage_sql {
    ($filter:literal, $rank:literal) => {
        concat!(
            extra_usage_accounts_cte!(),
            " SELECT e.account_id, e.bucket, e.is_enabled, e.in_use, e.monthly_limit, e.used_credits, e.utilization, \
                 e.currency, e.disabled_reason, e.overage_reset, e.source, e.spend_limit_minor, e.spend_used_minor, \
                 e.spend_percent, e.spend_currency, e.spend_exponent \
            FROM accounts a \
            JOIN extra_usage_samples e ON e.rowid = ( \
              SELECT s.rowid FROM extra_usage_samples s \
               WHERE s.account_id = a.account_id AND s.bucket >= ?1",
            $filter,
            " ORDER BY s.bucket DESC",
            $rank,
            " LIMIT 1) \
           WHERE a.account_id IS NOT NULL \
           ORDER BY e.account_id"
        )
    };
}

/// Binds `?1`, the day's first bucket.
const LATEST_EXTRA_USAGE_SQL: &str = latest_extra_usage_sql!("", ", s.source = 'head' DESC");

/// The rows of one `latest_extra_usage_sql!` statement over the day before `now`.
fn latest_extra_usage_of(
    conn: &Connection,
    sql: &str,
    now: i64,
) -> Result<Vec<ExtraUsageSampleRecord>, LedgerError> {
    let since = now / 1_000 - 86_400;
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params![since], row_to_extra_usage_sample)?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The newest row of the last day per account, one row each. A head and a poll may share the newest bucket, and the
/// head row answers for it, as the insert ranks a head the newest truth of its bucket.
pub fn latest_extra_usage(
    conn: &Connection,
    now: i64,
) -> Result<Vec<ExtraUsageSampleRecord>, LedgerError> {
    latest_extra_usage_of(conn, LATEST_EXTRA_USAGE_SQL, now)
}

/// Binds `?1`, the day's first bucket.
const LATEST_EXTRA_USAGE_POLLED_SQL: &str = latest_extra_usage_sql!(" AND s.source = 'poll'", "");

/// The newest extra-usage row of the last day per account whose source is `poll`: the row that carries the amounts,
/// which a later head row never hides.
pub fn latest_extra_usage_polled(
    conn: &Connection,
    now: i64,
) -> Result<Vec<ExtraUsageSampleRecord>, LedgerError> {
    latest_extra_usage_of(conn, LATEST_EXTRA_USAGE_POLLED_SQL, now)
}

/// Binds `?1`, the day's first bucket.
const LATEST_EXTRA_USAGE_SHARE_SQL: &str =
    latest_extra_usage_sql!(" AND s.utilization IS NOT NULL", ", s.source = 'head' DESC");

/// The newest extra-usage row of the last day per account that carries a share, ranked as `latest_extra_usage` ranks
/// a bucket's rows: a head that names the overage reset alone writes a row with none, which hides no earlier share.
pub fn latest_extra_usage_share(
    conn: &Connection,
    now: i64,
) -> Result<Vec<ExtraUsageSampleRecord>, LedgerError> {
    latest_extra_usage_of(conn, LATEST_EXTRA_USAGE_SHARE_SQL, now)
}

/// One span of hours over which the price list's revision is constant for the hourly rows: the SQL bounds (seconds,
/// half-open) and the instant the span prices at in milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub from_hour: i64,
    pub to_hour: i64,
    /// The last millisecond of the span's first hour, an instant at which `in_force` answers the revision every hour
    /// of the span that no entry splits reads at its end. A boundary hour of the span (`boundary_instants`) prices from
    /// its request rows instead, so a sum's reader binds it out of its statement. Raised to the price list's earliest
    /// instant when it lies below it, and a lifetime read's `i64::MIN` as `from_hour` reads that earliest instant, so
    /// the sentinel is not multiplied.
    pub at: i64,
}

/// The spans between `from_hour` and `to_hour` split at the start of the hour each revision of `prices` takes effect
/// in, so a SQL sum runs once per span and is priced at that span's revision, and one span when no revision starts
/// inside the range. A row of an hour no entry splits is priced whole by the revision in force at the end of its hour,
/// and the hour a revision starts in falls in that revision's span. A reader of the spans binds each boundary hour out
/// of its statement and prices that hour's stored rows by their parts (`row_parts`), so a request of the hour prices at
/// the revision in force when it arrived while its row is kept. The first span's `from_hour` is the caller's (so the
/// rows before the first revision's instant, which `in_force` reads at the first entry, stay in the sum) and its `at`
/// is clamped as `Span` says.
pub(crate) fn revision_spans(prices: &PriceRevisions, from_hour: i64, to_hour: i64) -> Vec<Span> {
    // Before the list's first entry `in_force` already reads that entry, so only the later entries move a revision.
    let mut edges: Vec<i64> = later_instants(prices, None)
        .map(hour_of)
        .filter(|hour| *hour > from_hour && *hour < to_hour)
        .collect();
    edges.sort_unstable();
    edges.dedup();
    let earliest = prices.instants().iter().min().copied().unwrap_or(i64::MIN);
    let starts = std::iter::once(from_hour).chain(edges.iter().copied());
    let ends = edges.iter().copied().chain(std::iter::once(to_hour));
    starts
        .zip(ends)
        .map(|(from, to)| Span {
            from_hour: from,
            to_hour: to,
            at: hour_end(from)
                .checked_mul(1_000)
                .map_or(earliest, |ms| (ms - 1).max(earliest)),
        })
        .collect()
}

/// The instants of the later entries of `prices` and, when given, of `costs` that lie after the first millisecond of
/// the hour that starts at `hour` (seconds) and before its end, in milliseconds, ascending and each once. An hour is a
/// boundary hour where the answer holds an instant. An entry on the hour's start and a list's first entry split
/// nothing, since `in_force` reads the same entry over the whole hour then. `costs` is `None` for a reader that prices
/// dollars alone.
pub(crate) fn boundary_instants(
    prices: &PriceRevisions,
    costs: Option<&CostRevisions>,
    hour: i64,
) -> Vec<i64> {
    let (start, end) = (hour * 1_000, hour_end(hour) * 1_000);
    let mut instants: Vec<i64> = later_instants(prices, costs)
        .filter(|at| *at > start && *at < end)
        .collect();
    instants.sort_unstable();
    instants.dedup();
    instants
}

/// The instants of every entry of both lists but each list's first, the ones that move a revision.
fn later_instants<'a>(
    prices: &'a PriceRevisions,
    costs: Option<&'a CostRevisions>,
) -> impl Iterator<Item = i64> + 'a {
    let cost_instants = costs.map_or(&[][..], |costs| costs.instants());
    [prices.instants(), cost_instants]
        .into_iter()
        .flat_map(|instants| instants.iter().skip(1))
        .copied()
}

/// The boundary hours of `[from_hour, to_hour)`, ascending, each with the instants `boundary_instants` answers for it.
/// Only the hours the lists' later entries fall in can answer one, so a long range costs no walk of its hours.
fn boundary_hours(
    prices: &PriceRevisions,
    costs: Option<&CostRevisions>,
    from_hour: i64,
    to_hour: i64,
) -> Vec<(i64, Vec<i64>)> {
    let mut hours: Vec<i64> = later_instants(prices, costs)
        .map(hour_of)
        .filter(|hour| *hour >= from_hour && *hour < to_hour)
        .collect();
    hours.sort_unstable();
    hours.dedup();
    hours
        .into_iter()
        .map(|hour| (hour, boundary_instants(prices, costs, hour)))
        .filter(|(_, instants)| !instants.is_empty())
        .collect()
}

/// A rollup row's key less its hour: an earlier side files its counts under it, and a stored row of the same hour
/// finds them by it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SideKey(i64, [String; 14]);

impl SideKey {
    fn of(row: &RollupRow) -> SideKey {
        SideKey(
            row.key_generation,
            [
                &row.key_id,
                &row.pool_id,
                &row.account_id,
                &row.canonical_model,
                &row.kind,
                &row.user_agent,
                &row.client,
                &row.effort,
                &row.request_class,
                &row.speed,
                &row.funding,
                &row.band,
                &row.tier,
                &row.classifier,
            ]
            .map(String::clone),
        )
    }

    /// `of` for a row its caller drops after the lookup, its strings moved out rather than cloned.
    fn take(row: &mut RollupRow) -> SideKey {
        SideKey(
            row.key_generation,
            [
                &mut row.key_id,
                &mut row.pool_id,
                &mut row.account_id,
                &mut row.canonical_model,
                &mut row.kind,
                &mut row.user_agent,
                &mut row.client,
                &mut row.effort,
                &mut row.request_class,
                &mut row.speed,
                &mut row.funding,
                &mut row.band,
                &mut row.tier,
                &mut row.classifier,
            ]
            .map(std::mem::take),
        )
    }
}

/// One earlier side of a boundary hour: the requests received under `at` and at or after the instant before it (the
/// hour's first millisecond for the first side), as the five token counts, the thinking count and the web search count
/// that `deltas_of` files under each rollup row key.
#[derive(Clone, Debug)]
pub(crate) struct Side {
    /// The instant of the entry that ends the side, in milliseconds.
    pub(crate) at: i64,
    pub(crate) counts: BTreeMap<SideKey, SideCounts>,
}

/// What one earlier side of a boundary hour holds under a row key, its tokens, its thinking tokens and its web
/// searches: the value of `Side::counts`.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SideCounts {
    pub(crate) usage: PinUsage,
    /// The thinking tokens among `usage.output`.
    pub(crate) thinking: u64,
    pub(crate) searches: u64,
}

impl SideCounts {
    /// The counts of a stored rollup row, or of a delta that `deltas_of` answers.
    fn of(row: &RollupRow) -> SideCounts {
        SideCounts {
            usage: row.usage(),
            thinking: row.thinking_tokens,
            searches: row.web_search_requests,
        }
    }

    /// The counts of `self` and `o` added, the tokens, the thinking tokens and the web searches.
    fn plus(self, o: SideCounts) -> SideCounts {
        SideCounts {
            usage: usage_sum(self.usage, o.usage),
            thinking: self.thinking + o.thinking,
            searches: self.searches + o.searches,
        }
    }

    /// `self` less `o`, `None` where a count of `o` stands above `self`'s.
    fn less(self, o: SideCounts) -> Option<SideCounts> {
        Some(SideCounts {
            usage: usage_less(self.usage, o.usage)?,
            thinking: self.thinking.checked_sub(o.thinking)?,
            searches: self.searches.checked_sub(o.searches)?,
        })
    }
}

/// The requests one statement of attempts binds, well under SQLite's limit on bound parameters.
const SIDE_CHUNK: usize = 500;

/// The earlier sides of the hour that starts at `hour` (seconds), one per instant of `instants` (milliseconds,
/// ascending, as `boundary_instants` answers them), folded from the hour's request rows and their attempts as
/// `refold_bands` folds a request: through `deltas_of` on `prices` under the landing's rules, since the rules move no
/// key and no token count. The read takes the requests received from the hour's first millisecond up to its last
/// instant, since each later request belongs to the stored row's remainder. A request that arrives on an entry's own
/// millisecond joins the side after it, as `in_force` reads that entry from its instant on. An hour whose request rows
/// the purge took answers sides that hold no count. The sides assume that today's `deltas_of` names the key under which
/// a kept request's tokens stand, so a request whose stored row keeps an older band can split a row of today's. A
/// `key` of `(key_id, key_generation)` reads that key's requests alone, its probes among them, for a reader of that
/// key's rows.
pub(crate) fn earlier_sides(
    conn: &Connection,
    hour: i64,
    instants: &[i64],
    prices: &PriceRevisions,
    key: Option<(&str, i64)>,
) -> Result<Vec<Side>, LedgerError> {
    let mut sides: Vec<Side> = instants
        .iter()
        .map(|at| Side {
            at: *at,
            counts: BTreeMap::new(),
        })
        .collect();
    let Some(last) = instants.last() else {
        return Ok(sides);
    };
    let mut fold = |requests: Vec<RequestRecord>| -> Result<(), LedgerError> {
        for (request, attempts) in with_attempts(conn, requests)? {
            let side = &mut sides[instants.partition_point(|at| *at <= request.received_at)];
            for mut delta in deltas_of(&request, &attempts, prices) {
                let delta_counts = SideCounts::of(&delta);
                let counts = side.counts.entry(SideKey::take(&mut delta)).or_default();
                *counts = counts.plus(delta_counts);
            }
        }
        Ok(())
    };
    let one_key = if key.is_some() {
        " AND key_id = ?3 AND key_generation = ?4"
    } else {
        ""
    };
    let mut stmt = conn.prepare_cached(&format!(
        "{REQUEST_SELECT} WHERE received_at >= ?1 AND received_at < ?2{one_key}"
    ))?;
    let requests = match key {
        Some((key_id, key_generation)) => stmt.query_map(
            params![hour * 1_000, last, key_id, key_generation],
            row_to_request,
        )?,
        None => stmt.query_map(params![hour * 1_000, last], row_to_request)?,
    };
    let mut chunk = Vec::with_capacity(SIDE_CHUNK);
    for request in requests {
        chunk.push(request?);
        if chunk.len() == SIDE_CHUNK {
            fold(std::mem::take(&mut chunk))?;
        }
    }
    fold(chunk)?;
    Ok(sides)
}

/// The five counts of `a` and `b` added.
pub(crate) fn usage_sum(a: PinUsage, b: PinUsage) -> PinUsage {
    PinUsage {
        input: a.input + b.input,
        cache_read: a.cache_read + b.cache_read,
        write_5m: a.write_5m + b.write_5m,
        write_1h: a.write_1h + b.write_1h,
        output: a.output + b.output,
    }
}

/// `a` less `b`, `None` where a count of `b` stands above `a`'s.
fn usage_less(a: PinUsage, b: PinUsage) -> Option<PinUsage> {
    Some(PinUsage {
        input: a.input.checked_sub(b.input)?,
        cache_read: a.cache_read.checked_sub(b.cache_read)?,
        write_5m: a.write_5m.checked_sub(b.write_5m)?,
        write_1h: a.write_1h.checked_sub(b.write_1h)?,
        output: a.output.checked_sub(b.output)?,
    })
}

/// The earlier sides one read loaded for each boundary hour of its range, keyed by the hour in seconds. A read whose
/// range holds no boundary hour holds none, and so does a reader that takes rows with no connection.
#[derive(Debug, Default)]
pub(crate) struct Sides(BTreeMap<i64, Vec<Side>>);

/// One piece of a split sum, in the order `split_sum` hands them on: each part of the range between the loaded boundary
/// hours, ascending, then each loaded boundary hour inside the range, ascending.
enum Piece {
    Hours { from_hour: i64, to_hour: i64 },
    Stored(i64),
}

impl Sides {
    /// The sides of each of `hours` on `conn`, as `boundary_hours` answers them. A reader loads them inside the
    /// transaction of its read of that hour's stored rows, so a request that lands during the read joins both or
    /// neither. The one reader that holds no transaction is the budget read `member_spends`, which runs on the writer's
    /// connection between two of the writer's batches, so no request lands during it.
    fn load(
        conn: &Connection,
        prices: &PriceRevisions,
        hours: &[(i64, Vec<i64>)],
        key: Option<(&str, i64)>,
    ) -> Result<Sides, LedgerError> {
        let mut sides = BTreeMap::new();
        for (hour, instants) in hours {
            sides.insert(*hour, earlier_sides(conn, *hour, instants, prices, key)?);
        }
        Ok(Sides(sides))
    }

    /// The sides of the boundary hours of `[from_hour, to_hour)` on `conn`. `costs` is `None` for a reader that prices
    /// dollars alone.
    pub(crate) fn on(
        conn: &Connection,
        prices: &PriceRevisions,
        costs: Option<&CostRevisions>,
        from_hour: i64,
        to_hour: i64,
    ) -> Result<Sides, LedgerError> {
        Sides::load(
            conn,
            prices,
            &boundary_hours(prices, costs, from_hour, to_hour),
            None,
        )
    }

    /// `on` for a reader of one key's rows that prices dollars alone: the sides hold that key's requests, since a side
    /// pairs with a row of its own key.
    pub(crate) fn on_key(
        conn: &Connection,
        prices: &PriceRevisions,
        key_id: &str,
        key_generation: i64,
        from_hour: i64,
        to_hour: i64,
    ) -> Result<Sides, LedgerError> {
        Sides::load(
            conn,
            prices,
            &boundary_hours(prices, None, from_hour, to_hour),
            Some((key_id, key_generation)),
        )
    }

    /// A priced SQL sum over `[from_hour, to_hour)` with the loaded boundary hours bound out: the range is cut around
    /// those hours and `piece` takes each part in order as a `Piece::Hours`, so the statement runs for every hour no
    /// entry splits. Then `piece` takes each loaded boundary hour inside the range as a `Piece::Stored`, ascending, to
    /// price that hour's stored rows by their parts, since `price_group` would price the hour whole at its end.
    fn split_sum(
        &self,
        from_hour: i64,
        to_hour: i64,
        mut piece: impl FnMut(Piece) -> Result<(), LedgerError>,
    ) -> Result<(), LedgerError> {
        let mut bound_out = Vec::new();
        let mut start = from_hour;
        for hour in self
            .0
            .keys()
            .copied()
            .filter(|hour| *hour >= from_hour && *hour < to_hour)
        {
            if hour > start {
                piece(Piece::Hours {
                    from_hour: start,
                    to_hour: hour,
                })?;
            }
            start = hour_end(hour);
            bound_out.push(hour);
        }
        if to_hour > start {
            piece(Piece::Hours {
                from_hour: start,
                to_hour,
            })?;
        }
        for hour in bound_out {
            piece(Piece::Stored(hour))?;
        }
        Ok(())
    }
}

/// One part of a stored row: the instant it prices at, its five token counts, its thinking count and its web search
/// count.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Part {
    /// In milliseconds.
    pub(crate) at: i64,
    pub(crate) counts: SideCounts,
}

impl Part {
    /// The row's own counts at the last millisecond of its hour.
    fn whole(row: &RollupRow) -> Part {
        Part {
            at: last_millisecond(row.hour),
            counts: SideCounts::of(row),
        }
    }
}

/// The parts `row_parts` answers, one for a row it prices whole.
pub(crate) enum Parts {
    Whole(std::iter::Once<Part>),
    Split(std::vec::IntoIter<Part>),
}

impl Iterator for Parts {
    type Item = Part;

    fn next(&mut self) -> Option<Part> {
        match self {
            Parts::Whole(part) => part.next(),
            Parts::Split(parts) => parts.next(),
        }
    }
}

/// The parts a stored row prices in, the one path every reader of the hourly sums takes from a row to its price: each
/// earlier side of the row's own key at the last millisecond before its instant, then the row less those counts at the
/// last millisecond of its hour. A row with no side of its key answers one part, its own counts at its hour's end,
/// whatever they hold, so a row the sides leave alone prices as one with no boundary. In a row with a side, a part with
/// no token is left out, since it would charge nothing and could null a figure. Where a count of the row's summed sides
/// stands above the row's own, the request rows are no split of the row, so it prices whole at its hour's end, as an
/// hour does whose request rows the purge took. A side that no stored row of the read carries prices nothing, since
/// the pairing starts from the rows. The pairing assumes that today's `deltas_of` names the key under which a kept
/// request's tokens stand.
pub(crate) fn row_parts(row: &RollupRow, sides: &Sides) -> Parts {
    let whole = Part::whole(row);
    let Some(hour) = sides.0.get(&row.hour) else {
        return Parts::Whole(std::iter::once(whole));
    };
    let key = SideKey::of(row);
    let mut earlier: Vec<Part> = hour
        .iter()
        .filter_map(|side| {
            side.counts.get(&key).map(|counts| Part {
                at: side.at - 1,
                counts: *counts,
            })
        })
        .collect();
    if earlier.is_empty() {
        return Parts::Whole(std::iter::once(whole));
    }
    let summed = earlier
        .iter()
        .fold(SideCounts::default(), |sum, part| sum.plus(part.counts));
    let Some(rest) = whole.counts.less(summed) else {
        return Parts::Whole(std::iter::once(whole));
    };
    earlier.push(Part {
        at: whole.at,
        counts: rest,
    });
    earlier.retain(|part| tokens_of(part.counts.usage) > 0);
    Parts::Split(earlier.into_iter())
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Totals {
    pub cost_usd: f64,
    pub requests: u64,
    pub tokens: u64,
    /// The billed rows' dollars, a part of `cost_usd`.
    pub billed_usd: f64,
    /// The plan rows as the Pro-week figure, `None` where a plan row with tokens priced nothing.
    pub equivalent: Option<f64>,
}

/// No row, so the figure is the sum of no plan row: zero, which `add` keeps until a row that priced nothing joins.
impl Default for Totals {
    fn default() -> Self {
        Totals {
            cost_usd: 0.0,
            requests: 0,
            tokens: 0,
            billed_usd: 0.0,
            equivalent: Some(0.0),
        }
    }
}

/// The five token sums in the order `summed_usage` reads them, then the web search sum: the priced sums that both
/// `PRICE_GROUP_SUMS` and the statement of `member_spends` hold, so both readers' column offsets follow one list.
macro_rules! priced_sums {
    () => {
        "SUM(input_tokens), SUM(cache_read_tokens), SUM(cache_write_5m_tokens), SUM(cache_write_1h_tokens), \
         SUM(output_tokens), SUM(web_search_requests)"
    };
}

/// The price columns, the hour and whether the rows are probes, which a SQL sum groups by beside its own column, and
/// the sums it answers in the order `price_group` reads them, spelled once for both totals. The client is a price
/// column, since its entrypoint names the regime a group's equivalent prices under, and so is the classifier, whose
/// call prices at no share. The probe rows group apart, since a group of them adds its dollars alone.
const PRICE_GROUP_COLUMNS: &str =
    "canonical_model, speed, band, funding, client, classifier, hour, kind = 'probe'";
const PRICE_GROUP_SUMS: &str = concat!("SUM(requests), ", priced_sums!());

/// A summed count read from column `i`, clamped at zero.
pub(crate) fn clamped_count(r: &Row<'_>, i: usize) -> rusqlite::Result<u64> {
    Ok(r.get::<_, i64>(i)?.max(0) as u64)
}

/// The five summed token counts read from column `at` on, input, cache read, both writes and output, each clamped at
/// zero.
fn summed_usage(r: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<PinUsage> {
    Ok(PinUsage {
        input: clamped_count(r, at)?,
        cache_read: clamped_count(r, at + 1)?,
        write_5m: clamped_count(r, at + 2)?,
        write_1h: clamped_count(r, at + 3)?,
        output: clamped_count(r, at + 4)?,
    })
}

/// One group of a priced SQL sum read from `offset`: its hour, and its requests, its five counts, its web searches and
/// its dollars, priced through `price_row` at the last millisecond of the group's own hour as an inference row, so the
/// revision and the peak factor are the hour's, the Pro-week figure against the anchor row at `now`, and the dollars
/// add the fee of the searches at that revision's cell. The group's hour is one no entry splits, since each reader
/// binds the boundary hours out of its sum. The sums' `NO_PLAN_PROBES` clause admits the probe rows the plan did not
/// fund, and a group of them answers its dollars alone, with no request and no token.
fn price_group(
    r: &rusqlite::Row<'_>,
    offset: usize,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> rusqlite::Result<(i64, Totals)> {
    // `UNATTRIBUTED` reads as no tier: the sums group by no tier, so one group can hold several.
    let group = RollupRow {
        canonical_model: r.get(offset)?,
        speed: r.get(offset + 1)?,
        band: r.get(offset + 2)?,
        funding: r.get(offset + 3)?,
        client: r.get(offset + 4)?,
        classifier: r.get(offset + 5)?,
        hour: r.get(offset + 6)?,
        kind: Kind::Inference.as_str().into(),
        tier: UNATTRIBUTED.into(),
        ..RollupRow::default()
    };
    let probes: bool = r.get(offset + 7)?;
    let usage = summed_usage(r, offset + 9)?;
    let key = group.price_key(last_millisecond(group.hour), now);
    let priced = price_with_searches(prices, costs, &key, usage, clamped_count(r, offset + 14)?);
    let (cost_usd, billed_usd, equivalent) = shared_of(&priced, key.funding, usage);
    let totals = Totals {
        cost_usd,
        requests: clamped_count(r, offset + 8)?,
        tokens: tokens_of(usage),
        billed_usd,
        equivalent,
    };
    Ok((
        group.hour,
        if probes {
            totals.dollars_only()
        } else {
            totals
        },
    ))
}

/// A stored row's totals as a group of a priced SQL sum answers them, the dollars and the Pro-week figure of each of
/// its parts priced through `priced`, the dollars with the fee of the part's web searches, and added up: a probe row's
/// dollars alone, and every other row's requests and tokens once, from the row.
fn row_totals(
    row: &RollupRow,
    sides: &Sides,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Totals {
    let (mut cost_usd, mut billed_usd, mut equivalent) = (0.0, 0.0, Some(0.0));
    for part in row_parts(row, sides) {
        let (usd, billed, figure) = shared_figures(row, part, prices, costs, now);
        cost_usd += usd;
        billed_usd += billed;
        equivalent = add_figures(equivalent, figure);
    }
    let totals = Totals {
        cost_usd,
        requests: row.requests,
        tokens: tokens_of(row.usage()),
        billed_usd,
        equivalent,
    };
    if row.kind == Kind::Probe.as_str() {
        totals.dollars_only()
    } else {
        totals
    }
}

impl Totals {
    /// A probe's totals, which add its dollars alone, with no request, no token and the zero figure of no plan row.
    fn dollars_only(self) -> Totals {
        Totals {
            cost_usd: self.cost_usd,
            billed_usd: self.billed_usd,
            ..Totals::default()
        }
    }

    pub fn add(&mut self, o: &Totals) {
        self.cost_usd += o.cost_usd;
        self.requests += o.requests;
        self.tokens += o.tokens;
        self.billed_usd += o.billed_usd;
        self.equivalent = add_figures(self.equivalent, o.equivalent);
    }
}

/// `equivalent` reads null when a part is unpriced, as `Totals::add` keeps it.
impl std::ops::AddAssign<&Totals> for Totals {
    fn add_assign(&mut self, other: &Totals) {
        Totals::add(self, other);
    }
}

/// Request, token, and cost totals per live key over `[since_hour, to_hour)`, a billed probe's dollars in and every
/// other figure of a probe row left out: the answer of `key_request_totals_by_generation` with only the live generation
/// of each id kept, so a key's row never carries an earlier holder's. `now` is the read's instant, whose anchor row
/// divides the Pro-week figure.
pub fn key_request_totals(
    conn: &Connection,
    since_hour: i64,
    to_hour: i64,
    live: &LiveKeys,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Result<BTreeMap<String, Totals>, LedgerError> {
    grouped_totals(
        conn,
        &["key_id", "key_generation"],
        (since_hour, to_hour),
        prices,
        costs,
        now,
        |r| {
            let (id, generation) = (r.get::<_, String>(0)?, r.get::<_, i64>(1)?);
            Ok((live.0.get(&id) == Some(&generation)).then_some(id))
        },
    )
}

/// Request, token, and cost totals per key and generation over `[since_hour, to_hour)`, a billed probe's dollars in
/// and every other figure of a probe row left out: the pair is grouped in SQL beside the price columns and the hour.
/// Every generation is answered, so a caller that keeps the answer across a key's creation or deletion filters the
/// live generations through [`LiveKeys::live_totals`], and a key created again under an id reads none of its earlier
/// holder's rows. `now` is the read's instant, whose anchor row divides the Pro-week figure.
pub fn key_request_totals_by_generation(
    conn: &Connection,
    since_hour: i64,
    to_hour: i64,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Result<BTreeMap<String, BTreeMap<i64, Totals>>, LedgerError> {
    let pairs = grouped_totals(
        conn,
        &["key_id", "key_generation"],
        (since_hour, to_hour),
        prices,
        costs,
        now,
        |r| Ok(Some((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))),
    )?;
    let mut out: BTreeMap<String, BTreeMap<i64, Totals>> = BTreeMap::new();
    for ((id, generation), totals) in pairs {
        out.entry(id).or_default().insert(generation, totals);
    }
    Ok(out)
}

/// The priced SQL sum of both totals reads over the hour range: grouped by `group_columns`, the price columns, the hour
/// and the probe rows apart, each group's price columns read after the group columns and its key by `key_of`, a group
/// whose key is `None` left out unpriced. The statement orders the groups as it groups them, so a key adds its groups'
/// figures in one order whichever plan SQLite picks. A boundary hour of the range is bound out of the statement: its
/// stored rows are read under the statement's own filter, each priced by its parts as `row_totals` prices it and added
/// to its key's totals. Whoever calls it, it reads the sides of a boundary hour and the hour's stored rows on one
/// state of the ledger, and it opens a read transaction of its own where the caller's connection holds none.
fn grouped_totals<K: Ord>(
    conn: &Connection,
    group_columns: &[&str],
    (since_hour, to_hour): (i64, i64),
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
    key_of: impl Fn(&rusqlite::Row<'_>) -> rusqlite::Result<Option<K>>,
) -> Result<BTreeMap<K, Totals>, LedgerError> {
    let offset = group_columns.len();
    let group_columns = group_columns.join(", ");
    on_one_snapshot(conn, |conn| {
        let sides = Sides::on(conn, prices, Some(&costs.revisions), since_hour, to_hour)?;
        let mut stmt = conn.prepare(&format!("SELECT {group_columns}, {PRICE_GROUP_COLUMNS}, {PRICE_GROUP_SUMS} FROM rollups_hourly WHERE {NO_PLAN_PROBES} AND hour >= ?1 AND hour < ?2 GROUP BY {group_columns}, {PRICE_GROUP_COLUMNS} ORDER BY {group_columns}, {PRICE_GROUP_COLUMNS}"))?;
        let mut rows_stmt: Option<rusqlite::Statement<'_>> = None;
        let mut out: BTreeMap<K, Totals> = BTreeMap::new();
        sides.split_sum(since_hour, to_hour, |piece| {
            match piece {
                Piece::Hours { from_hour, to_hour } => {
                    let rows = stmt.query_map(params![from_hour, to_hour], |r| {
                        let Some(key) = key_of(r)? else {
                            return Ok(None);
                        };
                        let (_, totals) = price_group(r, offset, prices, costs, now)?;
                        Ok(Some((key, totals)))
                    })?;
                    for row in rows {
                        if let Some((key, totals)) = row? {
                            out.entry(key).or_default().add(&totals);
                        }
                    }
                }
                Piece::Stored(hour) => {
                    let stmt = match rows_stmt.as_mut() {
                        Some(stmt) => stmt,
                        None => rows_stmt.insert(conn.prepare(&format!("SELECT {group_columns}, {ROLLUP_COLUMNS} FROM rollups_hourly WHERE {NO_PLAN_PROBES} AND hour >= ?1 AND hour < ?2"))?),
                    };
                    let rows = stmt.query_map(params![hour, hour_end(hour)], |r| {
                        let Some(key) = key_of(r)? else {
                            return Ok(None);
                        };
                        Ok(Some((key, row_to_rollup_at(r, offset)?)))
                    })?;
                    for row in rows {
                        if let Some((key, row)) = row? {
                            out.entry(key)
                                .or_default()
                                .add(&row_totals(&row, &sides, prices, costs, now));
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(out)
    })
}

/// The requests per account over `[since_hour, to_hour)`, probe rows left out, summed in one statement with no
/// pricing for a caller that reads the counts alone. A lifetime caller passes `i64::MIN` as `since_hour`.
pub fn account_request_counts(
    conn: &Connection,
    since_hour: i64,
    to_hour: i64,
) -> Result<BTreeMap<String, u64>, LedgerError> {
    let mut stmt = conn.prepare(
        "SELECT account_id, SUM(requests) FROM rollups_hourly \
         WHERE kind != 'probe' AND hour >= ?1 AND hour < ?2 GROUP BY account_id",
    )?;
    let rows = stmt.query_map(params![since_hour, to_hour], |r| {
        Ok((r.get::<_, String>(0)?, clamped_count(r, 1)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

#[derive(Clone, Debug, PartialEq)]
pub struct SessionActivity {
    pub key_id: String,
    pub key_generation: i64,
    pub session_id: String,
    pub last_request_at: i64,
    /// The newest request of the window that is no token count, null where every one was.
    pub last_inference_at: Option<i64>,
    pub model: String,
    pub account_id: Option<String>,
    /// The newest request of the session presented the retired secret, and under which rotation.
    pub on_retired_secret: bool,
    pub rotation_at: Option<i64>,
    /// The user agent of the session's newest client request, refused or served, as the client sent it.
    pub user_agent: Option<String>,
}

/// Every (key, key generation, session) with a client request since `since`, with the canonical model, the serving
/// account and the user agent of its newest request, and the receipt of its newest request that is no token count.
/// Grouped by generation as well as id, so a key id created again never merges its sessions with an earlier holder's.
/// Read from each session's own facts row, which the landing keeps at the session's newest client request, a refused
/// one included, through the index on the newest receipt. While the session totals' fill has not ended, a session
/// that holds no facts row yet is read from its request rows of the window, on the same snapshot.
pub fn session_activity(
    conn: &Connection,
    since: i64,
) -> Result<Vec<SessionActivity>, LedgerError> {
    static ENDED: LazyLock<String> = LazyLock::new(|| session_activity_statement(true));
    static FILLING: LazyLock<String> = LazyLock::new(|| session_activity_statement(false));
    // Read per call, since a landing can drop an ended cursor at run time.
    let mut stmt = conn.prepare_cached(if fill_ended(conn)? { &ENDED } else { &FILLING })?;
    let rows = stmt.query_map(params![since], |r| {
        Ok(SessionActivity {
            key_id: r.get(0)?,
            key_generation: r.get(1)?,
            session_id: r.get(2)?,
            last_request_at: r.get(3)?,
            last_inference_at: r.get(9)?,
            model: r.get(4)?,
            account_id: r.get(5)?,
            on_retired_secret: r.get(6)?,
            rotation_at: r.get(7)?,
            user_agent: r.get(8)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The activity statement: the facts rows from the instant on through the index, and, while the fill has not ended,
/// the scan's rows of each session with no mark.
fn session_activity_statement(fill_ended: bool) -> String {
    // A row whose receipt stands over no client request holds no newest request, and the arm over the request rows
    // lists no such session.
    let facts = format!(
        "SELECT key_id, key_generation, session_id, last_request_at, last_request_model, last_request_account_id, \
         last_request_retired, last_request_rotation_at, last_request_user_agent, \
         CASE WHEN last_inference_at >= ?1 THEN last_inference_at END \
         FROM session_facts INDEXED BY session_facts_last_request \
         WHERE last_request_at >= ?1 AND agent_id = '{RESERVED_ID}' AND last_request_id IS NOT NULL"
    );
    if fill_ended {
        return format!("{facts} ORDER BY last_request_at DESC");
    }
    let count_tokens = Kind::CountTokens.as_str();
    format!(
        "WITH recent AS (SELECT id, key_id, key_generation, session_id AS grp, received_at, canonical_model, \
         presented_retired, rotation_at, serving_account_id, user_agent, kind FROM requests \
         WHERE key_id IS NOT NULL AND session_id IS NOT NULL AND kind != 'probe' AND received_at >= ?1 \
         AND NOT EXISTS (SELECT 1 FROM session_facts f WHERE f.key_id = requests.key_id \
         AND f.key_generation = requests.key_generation AND f.session_id = requests.session_id \
         AND f.agent_id = '{RESERVED_ID}')), \
         ranked AS (SELECT recent.*, \
         ROW_NUMBER() OVER (PARTITION BY key_id, key_generation, grp ORDER BY received_at DESC, id DESC) AS nth, \
         MAX(CASE WHEN kind != '{count_tokens}' THEN received_at END) \
         OVER (PARTITION BY key_id, key_generation, grp) AS last_inference_at \
         FROM recent) \
         {facts} UNION ALL \
         SELECT key_id, key_generation, grp, received_at, canonical_model, \
         serving_account_id, \
         presented_retired, rotation_at, user_agent, last_inference_at \
         FROM ranked WHERE nth = 1 ORDER BY 4 DESC",
    )
}

/// A session's fork facts, read off its first client request. A session the ledger holds no client request for is
/// absent from the answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionIdentity {
    pub key_id: String,
    pub key_generation: i64,
    pub session_id: String,
    pub forked_from: Option<String>,
    pub fork_depth: Option<u32>,
    /// The receipt of the session's first request that is no probe, refused ones included, oldest by receipt and id.
    pub first_request_at: Option<i64>,
}

/// At three bound parameters per named session, four in `session_placements`, 900 sessions bind at most 3,600
/// parameters, a wide margin under the bundled SQLite's 32,766-parameter default cap: a call over more sessions than
/// this chunks and merges rather than tripping the cap.
pub(crate) const SESSION_IDENTITY_CHUNK: usize = 900;

/// For each `SessionSpendKey` named, with no time bound: a pin-only session (one whose requests, if any, are all older
/// than any activity window a caller applies elsewhere) is answered the same as a fresh one, since this query reads no
/// `since` bound of its own.
pub fn session_identities(
    conn: &Connection,
    sessions: &[SessionSpendKey],
) -> Result<Vec<SessionIdentity>, LedgerError> {
    let mut out = Vec::with_capacity(sessions.len());
    for chunk in sessions.chunks(SESSION_IDENTITY_CHUNK) {
        out.extend(session_identities_chunk(conn, chunk)?);
    }
    Ok(out)
}

/// The `named` table the identities read and the session totals' reads seek from, with its binds. Its placeholders
/// number from `?1`, so a statement's further binds go after these.
fn named_sessions(sessions: &[SessionSpendKey]) -> (String, Vec<rusqlite::types::Value>) {
    named_sessions_with(sessions, &[], |_| Vec::new())
}

/// `named_sessions` with `extra_columns` after the three key columns, each session binding the values `extra_of`
/// answers for it after its own three.
fn named_sessions_with(
    sessions: &[SessionSpendKey],
    extra_columns: &[&str],
    extra_of: impl Fn(&SessionSpendKey) -> Vec<rusqlite::types::Value>,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut binds = Vec::with_capacity(sessions.len() * (3 + extra_columns.len()));
    let values: Vec<String> = sessions
        .iter()
        .map(|key| {
            let mut tuple = key.binds().to_vec();
            tuple.extend(extra_of(key));
            format!("({})", bind_all(&tuple, &mut binds))
        })
        .collect();
    let columns = ["key_id", "key_generation", "session_id"]
        .into_iter()
        .chain(extra_columns.iter().copied())
        .collect::<Vec<_>>()
        .join(", ");
    (
        format!("named({columns}) AS (VALUES {})", values.join(", ")),
        binds,
    )
}

/// `session_identities_chunk`'s statement and its binds, spelled once so the plan test explains the statement the
/// read runs. Each named session costs two seeks of the session index, the marking request's lookup and the first
/// request's, each stopping early, and the two fork facts are read off the marking row by primary key. The
/// index is named: the lookup binds a key and a session, two indexes lead with one of them each, and the planner weighs
/// them by statistics the file may lack or that a key holding most rows can mislead.
fn session_identities_statement(
    sessions: &[SessionSpendKey],
) -> (String, Vec<rusqlite::types::Value>) {
    let (named, binds) = named_sessions(sessions);
    // The client's quota probe is an `inference` row ahead of the session's first main request and names no
    // fork, so the marker is read off the first refreshing or unclassed request, as the router records it.
    let refreshing = sql_list(REFRESHING_CLASSES);
    let sql = format!(
        "WITH {named}, \
         marked AS ( \
           SELECT n.key_id, n.key_generation, n.session_id, \
                  (SELECT r.id FROM requests r INDEXED BY requests_session \
                    WHERE r.session_id = n.session_id AND r.key_id = n.key_id AND r.key_generation = n.key_generation \
                      AND r.kind != 'probe' AND (r.request_class IS NULL OR r.request_class IN ({refreshing})) \
                    ORDER BY r.received_at ASC, r.id ASC LIMIT 1) AS marking_id, \
                  (SELECT r.received_at FROM requests r INDEXED BY requests_session \
                    WHERE r.session_id = n.session_id AND r.key_id = n.key_id AND r.key_generation = n.key_generation \
                      AND r.kind != 'probe' \
                    ORDER BY r.received_at ASC, r.id ASC LIMIT 1) AS first_request_at \
             FROM named n) \
         SELECT m.key_id, m.key_generation, m.session_id, r.forked_from, r.fork_depth, m.first_request_at \
           FROM marked m LEFT JOIN requests r ON r.id = m.marking_id"
    );
    (sql, binds)
}

fn session_identities_chunk(
    conn: &Connection,
    sessions: &[SessionSpendKey],
) -> Result<Vec<SessionIdentity>, LedgerError> {
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let (sql, binds) = session_identities_statement(sessions);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(binds), |r| {
        Ok(SessionIdentity {
            key_id: r.get(0)?,
            key_generation: r.get(1)?,
            session_id: r.get(2)?,
            forked_from: r.get(3)?,
            fork_depth: r.get::<_, Option<i64>>(4)?.map(|n| n as u32),
            first_request_at: r.get(5)?,
        })
    })?;
    // The statement answers every named session, and `requests.received_at` is never null, so a session reads no first
    // request exactly where it holds no request that is no probe, and the ledger holds no identity for it.
    Ok(rows
        .filter(|row| {
            !matches!(
                row,
                Ok(SessionIdentity {
                    first_request_at: None,
                    ..
                })
            )
        })
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Main's placements under each named session's key, keyed by the session: the count of its `pin_created` and
/// `pin_migrated` events that no helper call's placement marked, at or after the session's key generation and, where a
/// live key holds the id under another generation, before that live generation, so a historical row counts its own
/// holder's events alone. A session the ledger holds no such event of reads 0. Each named session binds four values,
/// the key, its generation, the session and the live generation that bounds it, and seeks the events' session index,
/// chunked as `session_identities` chunks its own.
pub fn session_placements(
    conn: &Connection,
    sessions: &[SessionSpendKey],
    live: &LiveKeys,
) -> Result<BTreeMap<SessionSpendKey, u64>, LedgerError> {
    let mut out = BTreeMap::new();
    for chunk in sessions.chunks(SESSION_IDENTITY_CHUNK) {
        out.extend(session_placements_chunk(conn, chunk, live)?);
    }
    Ok(out)
}

fn session_placements_chunk(
    conn: &Connection,
    sessions: &[SessionSpendKey],
    live: &LiveKeys,
) -> Result<Vec<(SessionSpendKey, u64)>, LedgerError> {
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let (named, binds) = named_sessions_with(sessions, &["live_generation"], |key| {
        let until = live
            .0
            .get(&key.key_id)
            .filter(|&&generation| generation != key.key_generation);
        vec![until.map_or(rusqlite::types::Value::Null, |&generation| {
            rusqlite::types::Value::Integer(generation)
        })]
    });
    let kinds = sql_list(&[PIN_CREATED, PIN_MIGRATED]);
    let sql = format!(
        "WITH {named} \
         SELECT n.key_id, n.key_generation, n.session_id, \
                (SELECT COUNT(*) FROM events e INDEXED BY events_session \
                  WHERE e.session_id = n.session_id AND e.at >= n.key_generation \
                    AND (n.live_generation IS NULL OR e.at < n.live_generation) \
                    AND e.key_id = n.key_id AND e.agent_id = '{MAIN_AGENT}' AND e.kind IN ({kinds}) \
                    AND COALESCE(json_extract(e.detail, '$.auxiliary_only'), 0) = 0) \
           FROM named n"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(binds), |r| {
        Ok((SessionSpendKey::read(r, 0)?, clamped_count(r, 3)?))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The UTC bounds of the budget period containing `now`, in milliseconds: a day is its own midnight to the
/// next, a month its first to the next month's first.
pub(crate) fn period_bounds(period: BudgetPeriod, now: i64) -> (i64, i64) {
    let midnight = |date: jiff::civil::Date| {
        date.to_zoned(jiff::tz::TimeZone::UTC)
            .expect("every civil midnight exists in UTC")
            .timestamp()
            .as_millisecond()
    };
    let date = jiff::Timestamp::from_millisecond(now)
        .expect("a routed clock value stays in jiff's timestamp range")
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    match period {
        BudgetPeriod::Day => (
            midnight(date),
            midnight(
                date.checked_add(jiff::Span::new().days(1))
                    .expect("a day past any date stays in jiff's date range"),
            ),
        ),
        BudgetPeriod::Month => (midnight(date.first_of_month()), spend_reset_estimate(now)),
    }
}

/// One budgeted period of one member, as the spend report and the retention take it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BudgetedMember {
    pub pool_id: String,
    pub account_id: String,
    pub period: BudgetPeriod,
    /// Sum the metered rows alone, those filed under `overage` or `fast` and a usage-based seat's under
    /// `usage_based`: a subscription member's plan-funded traffic is no spend.
    pub metered_only: bool,
}

/// The rows a member's spend sums: the member's own over the hours `?3` to `?4`, and its metered rows alone where `?5`
/// holds. The sum's statement and its read of a boundary hour's stored rows share it.
const MEMBER_SPEND_FILTER: &str = "pool_id = ?1 AND account_id = ?2 AND hour >= ?3 AND hour < ?4 \
     AND (?5 = 0 OR funding IN ('overage', 'fast', 'usage_based'))";

/// One budgeted period's spend of one member in its current period, summed from the hourly rollups and priced at
/// read time, a keepalive probe's cost included since it draws real money from an API-key member's budget the same
/// as any other request's. With `metered_only`, a subscription member's metered rows alone count, those filed under
/// `overage` or `fast`, and a usage-based seat's under `usage_based`. The row names the period kind and its UTC bounds
/// in ms (`period_end` is the next day or month boundary). Grouped by `canonical_model`, `speed` and `band`, one query
/// per span of `revision_spans(prices, ..)`, each group priced through `estimate_banded` at its band on
/// `prices.in_force(span.at)` with the fee of its web searches at that entry's cell, so a band row prices exactly at
/// the cells its attempts selected and a budget moves with the revision in force. A boundary hour of the price list is
/// bound out of the sum: its stored rows are read under the sum's own filter and each part of a row as `row_parts`
/// answers it prices through `estimate_banded` on the entry in force at the part's instant, with the fee of the part's
/// searches, from sides loaded once per call for every member. A model the revision lacks adds nothing, its searches'
/// fee included.
pub fn member_spends(
    conn: &Connection,
    members: &[BudgetedMember],
    now: i64,
    prices: &PriceRevisions,
) -> Result<Vec<MemberSpend>, LedgerError> {
    let mut out = Vec::with_capacity(members.len());
    let periods: Vec<(i64, i64)> = members
        .iter()
        .map(|member| period_bounds(member.period, now))
        .collect();
    let sides = match (
        periods.iter().map(|(start, _)| *start).min(),
        periods.iter().map(|(_, end)| *end).max(),
    ) {
        (Some(start), Some(end)) => Sides::on(conn, prices, None, start / 1_000, end / 1_000)?,
        _ => Sides::default(),
    };
    // Prepared once outside the per-member loop: a monthly member's period scans up to a month of rows, and
    // re-parsing the same statement text for every member in a pool would add nothing but overhead.
    let mut stmt = conn.prepare(&format!(
        "SELECT canonical_model, speed, band, {} \
         FROM rollups_hourly WHERE {MEMBER_SPEND_FILTER} GROUP BY canonical_model, speed, band",
        priced_sums!()
    ))?;
    let mut rows_stmt: Option<rusqlite::Statement<'_>> = None;
    // A model the revision cannot price contributes nothing: the analytics already read such a row as unpriced, and a
    // budget must not be tripped by a sum it cannot itself account for.
    let usd_of = |table: &PriceTable,
                  model: &str,
                  speed: &str,
                  band: &str,
                  usage: PinUsage,
                  searches: u64| {
        table
            .with_web_search(
                table.estimate_banded(model, Speed::of(Some(speed)), Band::of_rollup(band), usage),
                searches,
            )
            .map_or(0.0, |s| s.total())
    };
    for (
        BudgetedMember {
            pool_id,
            account_id,
            period,
            metered_only,
        },
        (period_start, period_end),
    ) in members.iter().zip(periods)
    {
        let mut spent_usd = 0.0;
        for span in revision_spans(prices, period_start / 1_000, period_end / 1_000) {
            let table = prices.in_force(span.at);
            sides.split_sum(span.from_hour, span.to_hour, |piece| {
                match piece {
                    Piece::Hours { from_hour, to_hour } => {
                        let rows = stmt.query_map(
                            params![pool_id, account_id, from_hour, to_hour, metered_only],
                            |r| {
                                Ok((
                                    r.get::<_, String>(0)?,
                                    r.get::<_, String>(1)?,
                                    r.get::<_, String>(2)?,
                                    summed_usage(r, 3)?,
                                    clamped_count(r, 8)?,
                                ))
                            },
                        )?;
                        for row in rows {
                            let (model, speed, band, usage, searches) = row?;
                            spent_usd += usd_of(table, &model, &speed, &band, usage, searches);
                        }
                    }
                    Piece::Stored(hour) => {
                        let rows_stmt = match rows_stmt.as_mut() {
                            Some(stmt) => stmt,
                            None => rows_stmt.insert(conn.prepare(&format!(
                                "SELECT {ROLLUP_COLUMNS} FROM rollups_hourly WHERE {MEMBER_SPEND_FILTER}"
                            ))?),
                        };
                        let rows = rows_stmt.query_map(
                            params![pool_id, account_id, hour, hour_end(hour), metered_only],
                            |r| row_to_rollup_at(r, 0),
                        )?;
                        for row in rows {
                            let row = row?;
                            for part in row_parts(&row, &sides) {
                                spent_usd += usd_of(
                                    prices.in_force(part.at),
                                    &row.canonical_model,
                                    &row.speed,
                                    &row.band,
                                    part.counts.usage,
                                    part.counts.searches,
                                );
                            }
                        }
                    }
                }
                Ok(())
            })?;
        }
        out.push(MemberSpend {
            pool_id: pool_id.clone(),
            account_id: account_id.clone(),
            period: *period,
            period_start,
            period_end,
            spent_usd,
            observed_at: now,
        });
    }
    Ok(out)
}

/// One pool's (or the pool-less records') parked rows: the accounts named, the count and the oldest `parked_at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParkedSummary {
    pub pool_id: Option<String>,
    pub account_ids: Vec<String>,
    pub count: u64,
    pub oldest_at: i64,
}

/// Every pool's parked rows, the pool-less records first and the pools in id order, each pool's accounts in id order.
/// Parked rows are rare, so the table is read whole rather than aggregated in SQL.
pub fn parked_summary(conn: &Connection) -> Result<Vec<ParkedSummary>, LedgerError> {
    let mut stmt = conn.prepare("SELECT pool_id, account_id, parked_at FROM parked_records")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, Option<String>>(0)?,
            r.get::<_, Option<String>>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut pools: BTreeMap<Option<String>, (BTreeSet<String>, u64, i64)> = BTreeMap::new();
    for row in rows {
        let (pool_id, account_id, parked_at) = row?;
        let (accounts, count, oldest_at) = pools
            .entry(pool_id)
            .or_insert_with(|| (BTreeSet::new(), 0, parked_at));
        accounts.extend(account_id);
        *count += 1;
        *oldest_at = (*oldest_at).min(parked_at);
    }
    Ok(pools
        .into_iter()
        .map(|(pool_id, (accounts, count, oldest_at))| ParkedSummary {
            pool_id,
            account_ids: accounts.into_iter().collect(),
            count,
            oldest_at,
        })
        .collect())
}

pub fn parked_count(conn: &Connection) -> Result<u64, LedgerError> {
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM parked_records", [], |r| r.get(0))?;
    Ok(count as u64)
}

/// Placements by rung over the whole hours the range from `since` to `until` touches, from the start of the hour that
/// holds `since` up to and not at the hour ceiling of `until`: `rung`, `placements`, `hits`, `cache_read_tokens`,
/// `promised_tokens`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PlacementRow {
    pub rung: String,
    pub placements: u64,
    pub hits: u64,
    pub cache_read_tokens: u64,
    pub promised_tokens: u64,
}

/// A `content` placement is a hit when the response's cache-read tokens reach the entry's promised
/// `prefix_tokens`; a `static` or `with_main` one is a hit when the response read anything, since the static
/// tier's own size is not on the usage and a read is the only fact the upstream gives. Counts the serving
/// attempt of a placed leg alone: a retry in place, a strip retry, or a 401 replay publishes the same trace on
/// every earlier pass, and `finish` writes usage onto the serving attempt alone, so a pass with none is not a
/// placement of its own, let alone a miss. The `clients` and `user_agents` patterns match each row's client and agent
/// folded as the rollups fold them, as `refusal_categories` matches them.
pub fn placements(
    conn: &Connection,
    filter: &RollupFilter,
    live: &LiveKeys,
    since: i64,
    until: i64,
) -> Result<Vec<PlacementRow>, LedgerError> {
    let (start, end) = request_bounds(since, until);
    let mut args: Vec<rusqlite::types::Value> = vec![start.into(), end.into()];
    let mut clauses: Vec<String> = Vec::new();
    key_lifetimes(&filter.keys, live, &mut args, &mut clauses);
    in_list_or_null("pool_id", &filter.pools, &mut args, &mut clauses);
    in_list("account_id", &filter.accounts, &mut args, &mut clauses);
    in_list(
        "canonical_model",
        &canonical_models(&filter.models),
        &mut args,
        &mut clauses,
    );
    in_list("kind", &filter.kinds, &mut args, &mut clauses);
    if !filter.probes_counted() {
        clauses.push("kind != 'probe'".into());
    }
    let extra = if clauses.is_empty() {
        String::new()
    } else {
        format!(" AND {}", clauses.join(" AND "))
    };
    // SQL does not express the fold, so the patterns match each raw pair in memory, grouped first so a pair repeated
    // across many placements folds once per rung.
    let sql = format!(
        "SELECT json_extract(a.selection, '$.placement.rung'), r.client, r.user_agent, COUNT(*), \
         SUM(CASE WHEN json_extract(a.selection, '$.placement.rung') = 'content' \
                  THEN CASE WHEN COALESCE(a.cache_read_tokens, 0) >= COALESCE(json_extract(a.selection, '$.placement.prefix_tokens'), 0) THEN 1 ELSE 0 END \
                  ELSE CASE WHEN COALESCE(a.cache_read_tokens, 0) > 0 THEN 1 ELSE 0 END END), \
         SUM(COALESCE(a.cache_read_tokens, 0)), SUM(COALESCE(json_extract(a.selection, '$.placement.prefix_tokens'), 0)) \
         FROM attempts a JOIN requests r ON r.id = a.request_id \
         WHERE json_extract(a.selection, '$.placement') IS NOT NULL \
         AND (a.input_tokens IS NOT NULL OR a.output_tokens IS NOT NULL OR a.cache_read_tokens IS NOT NULL \
              OR a.cache_write_5m_tokens IS NOT NULL OR a.cache_write_1h_tokens IS NOT NULL) \
         AND r.received_at >= ?1 AND r.received_at < ?2{extra} GROUP BY 1, 2, 3"
    );
    let mut stmt = conn.prepare(&sql)?;
    let groups = stmt.query_map(params_from_iter(args), |r| {
        Ok((
            r.get::<_, Option<String>>(1)?,
            r.get::<_, Option<String>>(2)?,
            PlacementRow {
                rung: r.get(0)?,
                placements: r.get::<_, i64>(3)? as u64,
                hits: r.get::<_, i64>(4)? as u64,
                cache_read_tokens: r.get::<_, i64>(5)? as u64,
                promised_tokens: r.get::<_, i64>(6)? as u64,
            },
        ))
    })?;
    let mut rows: BTreeMap<String, PlacementRow> = BTreeMap::new();
    for group in groups {
        let (client, user_agent, group) = group?;
        if !passes_request_patterns(
            &filter.clients,
            &filter.user_agents,
            client.as_deref(),
            user_agent.as_deref(),
        ) {
            continue;
        }
        rows.entry(group.rung.clone())
            .and_modify(|row| {
                row.placements += group.placements;
                row.hits += group.hits;
                row.cache_read_tokens += group.cache_read_tokens;
                row.promised_tokens += group.promised_tokens;
            })
            .or_insert(group);
    }
    Ok(rows.into_values().collect())
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TrafficBucket {
    pub at: i64,
    pub requests: u64,
    pub failed: u64,
    pub tokens: u64,
    pub cost_usd: f64,
    /// The billed rows' dollars, a part of `cost_usd`.
    pub billed_usd: f64,
    /// The plan rows as the Pro-week figure, `None` where a plan row with tokens priced nothing.
    pub equivalent: Option<f64>,
}

/// No row, so the figure is the sum of no plan row: zero, which the fold keeps until a row that priced nothing joins.
impl Default for TrafficBucket {
    fn default() -> Self {
        TrafficBucket {
            at: 0,
            requests: 0,
            failed: 0,
            tokens: 0,
            cost_usd: 0.0,
            billed_usd: 0.0,
            equivalent: Some(0.0),
        }
    }
}

/// Every bucket in the range from the rollups of one pool, a billed probe's dollars in and every other figure of a
/// probe row left out, read as `pools_traffic` reads it for the pool alone.
#[allow(clippy::too_many_arguments)]
pub async fn pool_traffic(
    db: &Arc<LedgerDb>,
    pool_id: &str,
    from_hour: i64,
    to_hour: i64,
    bucket_seconds: i64,
    prices: Arc<PriceRevisions>,
    costs: Arc<PlanTables>,
    now: i64,
) -> Result<Vec<TrafficBucket>, LedgerError> {
    let pool_ids = vec![pool_id.to_string()];
    let mut traffic = db
        .read(move |c| {
            pools_traffic(
                c,
                &pool_ids,
                from_hour,
                to_hour,
                bucket_seconds,
                &prices,
                &costs,
                now,
            )
        })
        .await?;
    Ok(traffic.remove(pool_id).unwrap_or_default())
}

/// Every bucket in the range per pool of `pool_ids`, a billed probe's dollars in and every other figure of a probe row
/// left out, from one statement on `conn` that sums each pool's rows by the price columns and the hour, so several
/// pools read the table once and no row is decoded. Each group's dollars and Pro-week figure are priced from its summed
/// counts through `price_group`, the figure against the anchor row in force at `now`, and a group of probes counts no
/// failed request. The statement orders the groups as it groups them, so a bucket adds its groups' figures in one order
/// whichever plan SQLite picks. A boundary hour of the range is bound out of the statement: its stored rows are read
/// under the statement's own filter and each folds in as `TrafficFold::add` folds a row, priced by its parts. A pool
/// without a row answers its zero buckets, and an empty `pool_ids` answers an empty map and runs no statement. Whoever
/// calls it, it reads the sides of a boundary hour and the hour's stored rows on one state of the ledger, and it opens
/// a read transaction of its own where the caller's connection holds none.
#[allow(clippy::too_many_arguments)]
pub fn pools_traffic(
    conn: &Connection,
    pool_ids: &[String],
    from_hour: i64,
    to_hour: i64,
    bucket_seconds: i64,
    prices: &PriceRevisions,
    costs: &PlanTables,
    now: i64,
) -> Result<BTreeMap<String, Vec<TrafficBucket>>, LedgerError> {
    if pool_ids.is_empty() {
        return Ok(BTreeMap::new());
    }
    on_one_snapshot(conn, |conn| {
        let sides = Sides::on(conn, prices, Some(&costs.revisions), from_hour, to_hour)?;
        let fold = TrafficFold::new(
            from_hour,
            to_hour,
            bucket_seconds,
            prices,
            costs,
            now,
            sides,
        )?;
        let mut out: BTreeMap<String, Vec<TrafficBucket>> = pool_ids
            .iter()
            .map(|pool_id| (pool_id.clone(), fold.zero.clone()))
            .collect();
        let mut args: Vec<rusqlite::types::Value> = vec![from_hour.into(), to_hour.into()];
        let mut clauses = vec![format!("{NO_PLAN_PROBES} AND hour >= ?1 AND hour < ?2")];
        pool_term(pool_ids, &[], &mut args, &mut clauses);
        let filter = clauses.join(" AND ");
        let mut stmt = conn.prepare(&format!(
            "SELECT pool_id, \
             SUM(CASE WHEN kind = 'probe' THEN 0 ELSE MAX(MAX(requests - succeeded, 0) - client_canceled, 0) END), \
             {PRICE_GROUP_COLUMNS}, {PRICE_GROUP_SUMS} \
             FROM rollups_hourly WHERE {filter} GROUP BY pool_id, {PRICE_GROUP_COLUMNS} \
             ORDER BY pool_id, {PRICE_GROUP_COLUMNS}"
        ))?;
        let mut rows_args = args.clone();
        let mut rows: Option<rusqlite::Statement<'_>> = None;
        fold.sides.split_sum(from_hour, to_hour, |piece| {
            match piece {
                Piece::Hours { from_hour, to_hour } => {
                    (args[0], args[1]) = (from_hour.into(), to_hour.into());
                    let groups = stmt.query_map(params_from_iter(&args), |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            clamped_count(r, 1)?,
                            price_group(r, 2, prices, costs, now)?,
                        ))
                    })?;
                    for group in groups {
                        let (pool_id, failed, (hour, totals)) = group?;
                        if let Some(buckets) = out.get_mut(&pool_id) {
                            fold.add_sums(buckets, hour, failed, &totals);
                        }
                    }
                }
                Piece::Stored(hour) => {
                    let rows = match rows.as_mut() {
                        Some(rows) => rows,
                        None => rows.insert(conn.prepare(&format!(
                            "SELECT {ROLLUP_COLUMNS} FROM rollups_hourly WHERE {filter}"
                        ))?),
                    };
                    (rows_args[0], rows_args[1]) = (hour.into(), hour_end(hour).into());
                    for row in
                        rows.query_map(params_from_iter(&rows_args), |r| row_to_rollup_at(r, 0))?
                    {
                        let row = row?;
                        if let Some(buckets) = out.get_mut(&row.pool_id) {
                            fold.add(buckets, &row);
                        }
                    }
                }
            }
            Ok(())
        })?;
        Ok(out)
    })
}

/// The zero buckets of a traffic range and the fold that adds figures to the bucket of their hour, nothing before the
/// first bucket or past the last. The pool readers add each priced group of their sum and each stored row of a
/// boundary hour, and the dashboard's day each rollup row of its read, which leaves the plan's probe rows out and adds
/// a billed probe's dollars alone. A row prices by its parts against the sides the read loaded.
struct TrafficFold<'a> {
    first: i64,
    bucket_seconds: i64,
    zero: Vec<TrafficBucket>,
    prices: &'a PriceRevisions,
    costs: &'a PlanTables,
    now: i64,
    sides: Sides,
}

impl<'a> TrafficFold<'a> {
    fn new(
        from_hour: i64,
        to_hour: i64,
        bucket_seconds: i64,
        prices: &'a PriceRevisions,
        costs: &'a PlanTables,
        now: i64,
        sides: Sides,
    ) -> Result<Self, LedgerError> {
        let first = first_edge(from_hour, to_hour, bucket_seconds)?;
        let zero = bucket_starts(first, to_hour, bucket_seconds)
            .map(|at| TrafficBucket {
                at: at * 1_000,
                ..TrafficBucket::default()
            })
            .collect();
        Ok(TrafficFold {
            first,
            bucket_seconds,
            zero,
            prices,
            costs,
            now,
            sides,
        })
    }

    fn add(&self, out: &mut [TrafficBucket], r: &RollupRow) {
        let totals = row_totals(r, &self.sides, self.prices, self.costs, self.now);
        let failed = if r.kind == Kind::Probe.as_str() {
            0
        } else {
            r.requests
                .saturating_sub(r.succeeded)
                .saturating_sub(r.client_canceled)
        };
        self.add_sums(out, r.hour, failed, &totals);
    }

    fn add_sums(&self, out: &mut [TrafficBucket], hour: i64, failed: u64, totals: &Totals) {
        if let Some(bucket) = bucket_slot(out, self.first, self.bucket_seconds, hour) {
            bucket.requests += totals.requests;
            bucket.failed += failed;
            bucket.tokens += totals.tokens;
            bucket.cost_usd += totals.cost_usd;
            bucket.billed_usd += totals.billed_usd;
            bucket.equivalent = add_figures(bucket.equivalent, totals.equivalent);
        }
    }
}

/// The range and scope of a burn, rewrite or moves series; `RollupFilter` is the analytics routes' filter.
#[derive(Clone, Debug, Default)]
pub struct SeriesFilter {
    /// Milliseconds; the range is `from` inclusive to `to` exclusive.
    pub from: i64,
    pub to: i64,
    /// One point per bucket, from `bucket_seconds(from, to)`; buckets align with the hour edges as `series` aligns
    /// them.
    pub bucket_seconds: i64,
    /// Account ids. Empty means every account. The one scope `rewrite_series` and `moves_by_reason_and_fit` read, since
    /// the account rollups carry no other dimension.
    pub accounts: Vec<String>,
    /// Key selectors as a `keys=` filter names them: a bare id names the live generation, `<id>@<generation>` that one,
    /// and the reserved id its rows at any generation. Empty means every key, and selectors none of which names a
    /// lifetime select no row.
    pub keys: Vec<String>,
    /// Pool ids. Empty means every pool.
    pub pools: Vec<String>,
}

/// The first bucket's edge at or below `start`, in seconds, once the range up to `end` passes the guard every series
/// reader shares: the bucket must be positive, and the points from the edge to `end` at most `MAX_POINTS`.
fn first_edge(start: i64, end: i64, bucket_seconds: i64) -> Result<i64, LedgerError> {
    // Checked before the division below it: `div_euclid` panics on a zero bucket, which `SeriesFilter::default()`
    // carries, rather than answering a range the guard below could still refuse.
    if bucket_seconds <= 0 {
        return Err(LedgerError::Range(
            "bucket_seconds must be positive".to_string(),
        ));
    }
    let first = start.div_euclid(bucket_seconds) * bucket_seconds;
    // The ceiling: the readers answer a trailing partial bucket as a point of its own.
    let count = (end - first).saturating_add(bucket_seconds - 1) / bucket_seconds;
    if !(0..=MAX_POINTS).contains(&count) {
        return Err(LedgerError::Range(format!(
            "the range needs {count} points, and the most a chart carries is {MAX_POINTS}"
        )));
    }
    Ok(first)
}

/// The first and the last bucket edge of `[from, to)` in milliseconds, in seconds, past the guard every series reader
/// shares.
fn series_edges(from: i64, to: i64, bucket_seconds: i64) -> Result<(i64, i64), LedgerError> {
    let last = hour_ceil(to);
    let first = first_edge(from / 1_000, last, bucket_seconds)?;
    Ok((first, last))
}

/// The bucket edges a `SeriesFilter` reads over, past the guard every series reader shares.
fn bucket_range(filter: &SeriesFilter) -> Result<(i64, i64), LedgerError> {
    series_edges(filter.from, filter.to, filter.bucket_seconds)
}

/// The rollup hours a `SeriesFilter` reads, from the hour that holds `from` up to the hour ceiling of `to`, in seconds,
/// past the guard every series reader shares. A six-hour or daily bucket's first edge can lie before the first of these
/// hours, so a reader that keeps its points on the bucket grid still sums no hour before the range's own.
fn rollup_hours(filter: &SeriesFilter) -> Result<(i64, i64), LedgerError> {
    let (_, last) = bucket_range(filter)?;
    Ok((hour_of(filter.from), last))
}

/// The request bounds of a range in milliseconds: the start of the hour that holds `from`, and the hour ceiling of `to`
/// as the first instant past the window, so a read of the request rows counts the whole hours the rollup reads do.
fn request_bounds(from: i64, to: i64) -> (i64, i64) {
    (hour_of(from) * 1_000, hour_ceil(to) * 1_000)
}

/// Every bucket start of `[first, last)`, a trailing partial bucket included. The bucket must be positive.
fn bucket_starts(first: i64, last: i64, bucket_seconds: i64) -> impl Iterator<Item = i64> {
    (first..last).step_by(bucket_seconds as usize)
}

/// The point of `points` whose bucket holds `hour`, the first bucket starting at `first`: `None` past the last point
/// and before `first`, where the truncating division would file the hour in the first bucket.
fn bucket_slot<T>(points: &mut [T], first: i64, bucket_seconds: i64, hour: i64) -> Option<&mut T> {
    if hour < first {
        return None;
    }
    points.get_mut(((hour - first) / bucket_seconds) as usize)
}

/// One point of the burn series: a subscription row's tokens as the share of the account tier's own windows it
/// recorded (the 5-hour share weighed by the band at the row's instant, the 7-day share unbanded), answered where the
/// read's groups each hold one account's rows, and as each plan tier's figures under every grouping, a billed row's
/// dollars in `usd` and a plan row's list dollars in `plan_usd`. A share is `None` on a window while no subscription
/// row of the bucket could be priced on it, or while any row of the bucket with a tier could not be, save a free
/// classifier call, which spends no window.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct BurnPoint {
    /// Milliseconds, like every other series' `at`.
    pub at: i64,
    pub cached_tokens: u64,
    pub five_hour_share: Option<f64>,
    pub seven_day_share: Option<f64>,
    /// The model week's share beside the two shared windows, where the 5-hour and 7-day shares are answered. `None`
    /// where no row of the bucket is on a model with a week of its own, and latched as the shared windows are.
    pub model_week_share: Option<f64>,
    /// Every token of the bucket's rows, all five types, whatever the tables priced: zero for an idle bucket, so a
    /// reader tells an idle bucket from one whose traffic no table priced.
    pub tokens: u64,
    pub uncached_tokens: u64,
    pub usd: f64,
    /// The list dollars of the bucket's plan-funded rows at the API price revision in force at each row, 0 for a
    /// bucket with no plan row. `usd` keeps the billed rows alone.
    pub plan_usd: f64,
    /// The bucket's plan rows as the share of each plan tier's 7-day window they spend, keyed by every tier a loaded
    /// cost revision's `capacity` map names, each row scaled under the revision in force at its instant and its own
    /// regime before the sum, whatever tier served it, under every grouping. A billed row and a free classifier call
    /// add a zero to every entry, so a bucket with tokens and no plan row reads 0 on each tier. `None` on every entry
    /// for an idle bucket and for one holding a plan row whose model has no weight, and on one tier's entry where a
    /// plan row's revision does not size that tier's window. The anchor tier's entry is the Pro-week figure under one
    /// revision.
    pub equivalent_by_tier: BTreeMap<String, Option<f64>>,
    /// The same rows as the share of each tier's 5-hour window, each row under the band of its own hour, or of its
    /// completion in the session series, under every grouping and bucket size. `None` in the same cases, each window
    /// read by itself, so a tier sized on the 5-hour window alone reads a number here and `None` on the 7-day window.
    pub five_hour_equivalent_by_tier: BTreeMap<String, Option<f64>>,
    /// The bucket's plan rows whose model draws the Fable week as the share of each tier's Fable week, and a zero for
    /// every other row with tokens, so a bucket with traffic and no such row reads 0 on each tier. `None` on every
    /// entry for an idle bucket and for one holding a Fable-week row whose model has no weight, and on one tier's entry
    /// where a Fable-week row's revision does not size that tier's week.
    pub fable_equivalent_by_tier: BTreeMap<String, Option<f64>>,
    /// True for a bucket holding a plan row with tokens whose model has no weight on the 7-day window, so a `None`
    /// entry with the flag false is an idle bucket, a tier a row's revision does not size, or an entry of the 5-hour or
    /// the Fable map on a model whose override weighs the 7-day window alone.
    pub unpriced: bool,
}

/// One figure of a burn bucket summed row by row: `Idle` until a row adds to it, and `Unpriced` once a row it should
/// price priced nothing, whichever row came first, so a partial sum never reads as the bucket's figure.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Latch {
    #[default]
    Idle,
    Sum(f64),
    Unpriced,
}

impl Latch {
    fn add(&mut self, figure: Option<f64>) {
        *self = match (*self, figure) {
            (Latch::Unpriced, _) | (_, None) => Latch::Unpriced,
            (Latch::Idle, Some(figure)) => Latch::Sum(figure),
            (Latch::Sum(sum), Some(figure)) => Latch::Sum(sum + figure),
        };
    }

    fn figure(self) -> Option<f64> {
        match self {
            Latch::Sum(sum) => Some(sum),
            Latch::Idle | Latch::Unpriced => None,
        }
    }
}

/// A burn bucket's figures as its rows are priced in, read out as its `BurnPoint` once they are all in.
#[derive(Clone, Debug, Default)]
pub(crate) struct BurnSums {
    at: i64,
    cached_tokens: u64,
    five_hour_share: Latch,
    seven_day_share: Latch,
    model_week_share: Latch,
    tokens: u64,
    uncached_tokens: u64,
    usd: f64,
    plan_usd: f64,
    /// Every tier of the read's key set from the bucket's construction, so an idle bucket answers each with `None`.
    tiers: BTreeMap<String, TierSums>,
    unpriced: bool,
}

/// One plan tier's three figures in a burn bucket, each latched by itself, so a tier a row's revision sizes on one
/// window keeps its sum there.
#[derive(Clone, Copy, Debug, Default)]
struct TierSums {
    seven_day: Latch,
    five_hour: Latch,
    fable_week: Latch,
}

impl BurnSums {
    /// The point, each tier's entry its latch's figure.
    pub(crate) fn point(self) -> BurnPoint {
        let BurnSums {
            at,
            cached_tokens,
            five_hour_share,
            seven_day_share,
            model_week_share,
            tokens,
            uncached_tokens,
            usd,
            plan_usd,
            tiers,
            unpriced,
        } = self;
        let mut equivalent_by_tier = BTreeMap::new();
        let mut five_hour_equivalent_by_tier = BTreeMap::new();
        let mut fable_equivalent_by_tier = BTreeMap::new();
        for (tier, sums) in tiers {
            equivalent_by_tier.insert(tier.clone(), sums.seven_day.figure());
            five_hour_equivalent_by_tier.insert(tier.clone(), sums.five_hour.figure());
            fable_equivalent_by_tier.insert(tier, sums.fable_week.figure());
        }
        BurnPoint {
            at,
            cached_tokens,
            five_hour_share: five_hour_share.figure(),
            seven_day_share: seven_day_share.figure(),
            model_week_share: model_week_share.figure(),
            tokens,
            uncached_tokens,
            usd,
            plan_usd,
            equivalent_by_tier,
            five_hour_equivalent_by_tier,
            fable_equivalent_by_tier,
            unpriced,
        }
    }

    /// A priced row's share of each tier's windows under the cost revision in force at the key's `at` and the regime
    /// its entrypoint names, its band read at the key's `band_at`, else its `at`. `tier_shares` divides as `share_at`
    /// does, in the Pro-week figure's order, so under one revision the anchor tier's entry reads that figure to the
    /// last digit.
    fn add_tiers(&mut self, tables: &PlanTables, key: &RowKey<'_>, usage: PinUsage) {
        let costs = tables.revisions.in_force(key.at);
        // Neither a billed row nor a free classifier call spends a plan window, so each adds a zero ahead of any
        // tier's size.
        let plan = key.funding == Funding::Plan && !key.free();
        if !plan {
            for sums in self.tiers.values_mut() {
                sums.seven_day.add(Some(0.0));
                sums.five_hour.add(Some(0.0));
                sums.fable_week.add(Some(0.0));
            }
            return;
        }
        let fable_week = model_week(key.model) == Some(SEVEN_DAY_FABLE);
        let (weights, shares) = costs.tier_shares(
            key.entrypoint,
            key.model,
            usage,
            key.band_at.unwrap_or(key.at),
            self.tiers.keys().map(String::as_str),
            [
                Some(SEVEN_DAY),
                Some(FIVE_HOUR),
                fable_week.then_some(SEVEN_DAY_FABLE),
            ],
        );
        for (sums, [seven_day, five_hour, fable]) in self.tiers.values_mut().zip(shares) {
            sums.seven_day.add(seven_day);
            sums.five_hour.add(five_hour);
            // A row off the Fable week adds a zero, so a busy bucket never reads idle there.
            sums.fable_week
                .add(if fable_week { fable } else { Some(0.0) });
        }
        // The model's weight alone sets the flag, so a tier the revision does not size never reads as unpriced.
        self.unpriced |= weights[0].is_none();
    }
}

/// The row's funding decides its unit, so the kind the registry holds for the account now has no say and a deleted
/// or recreated account moves no dollar into a share. `price_request` answers the row's read-time dollars, a billed
/// row's in `usd` and a plan row's in `plan_usd`, and, where `shares` holds and the row recorded a tier, the shares of
/// that tier's windows (each banded at the key's `band_at`, else its `at`). A plan row with no tier recorded prices no
/// share and still its figures. A free classifier call spends no window, so it leaves out a window its tier does not
/// size, and on a tier the revision does not size it leaves every window as the bucket's other rows set it. A fast row
/// and one in overage add their dollars and a zero share where the tables size the tier: fast mode spends usage
/// credits and overage is billed in dollars, neither draws a plan window, and the zero still tells a reader the
/// account is priced in its window unit. The figures scale the row to each plan tier before the bucket sums them, as
/// `BurnSums::add_tiers` reads them, so a bucket with tokens and no plan row reads 0 on every tier and only an idle
/// bucket reads `None` on every one. A bucket holding a row the table cannot price answers `None` on that window and
/// in each entry that row latched, whichever row came first, and a row with no token has nothing to price and leaves
/// every figure as the other rows set it. The shares and the dollars are `price_request`'s, its dollars with the fee
/// of `searches`. A session's totals price through `price_request` too, and its burn passes each attempt's searches,
/// so a session's spend and its burn series both count the fee and price one way.
pub(crate) fn price_usage(
    point: &mut BurnSums,
    prices: &PriceRevisions,
    tables: &PlanTables,
    key: RowKey<'_>,
    usage: PinUsage,
    searches: u64,
    shares: bool,
) {
    let key = RowKey {
        tier: key.tier.filter(|_| shares),
        ..key
    };
    let Some(price) = price_request(prices, tables, key, usage, searches) else {
        return;
    };
    // A window the price leaves out keeps what the bucket's other rows set.
    let shares = price.shares.unwrap_or_default();
    let windows = [
        (Some(FIVE_HOUR), &mut point.five_hour_share),
        (Some(SEVEN_DAY), &mut point.seven_day_share),
        (model_week(key.model), &mut point.model_week_share),
    ]
    .into_iter()
    .filter_map(|(window, latch)| Some((*shares.get(window?)?, latch)));
    if price.funding == Funding::Plan {
        point.plan_usd += price.usd;
    } else {
        point.usd += price.usd;
    }
    windows.for_each(|(share, latch)| latch.add(share));
    point.add_tiers(tables, &key, usage);
    point.cached_tokens += usage.cache_read;
    point.tokens += tokens_of(usage);
    point.uncached_tokens += usage.input;
}

/// The fee of `searches` web searches on a row priced at `key`: the `web_search` cell of the revision in force at the
/// key's instant. Each other reader leaves a row of a model that the revision lacks unpriced, so such a row's searches
/// add no fee either.
fn search_fee(prices: &PriceRevisions, key: &RowKey<'_>, searches: u64) -> f64 {
    if searches == 0 {
        return 0.0;
    }
    let table = prices.in_force(key.at);
    if table.price(key.model).is_some() {
        table.web_search_fee(searches)
    } else {
        0.0
    }
}

/// What one request's serving attempt costs: the `price_row` call that `price_usage` prices a usage row through, under
/// the funding, the tier, the entrypoint, the classifier and the band at the attempt's completion.
#[derive(Debug)]
pub struct RequestPrice {
    pub funding: Funding,
    /// The serving attempt's list dollars through `price_usd`, zero for a client classifier call the plan paid, with
    /// `search_fee` of its web searches on them.
    pub usd: f64,
    /// A plan row's Pro-week figure, `None` where the cost model prices nothing for it, and `Some(0.0)` on a billed
    /// row.
    pub equivalent: Option<f64>,
    /// A plan row's shares of its tier's windows as `Priced::plan_shares` answers them, keyed `five_hour`,
    /// `seven_day`, `seven_day_<family>`, a window the tables do not size `None`, and a billed row's zero on each
    /// window its tier sizes, none for an api_key row. A free classifier call spends no window, so it leaves out a
    /// window its tier does not size. `None` without a tier and for a free call on a tier the revision does not size.
    pub shares: Option<WindowShares>,
}

/// `None` for a usage with no token, which prices nothing, its web searches included, as `price_usage` returns early
/// for it.
pub(crate) fn price_request(
    prices: &PriceRevisions,
    tables: &PlanTables,
    key: RowKey<'_>,
    usage: PinUsage,
    searches: u64,
) -> Option<RequestPrice> {
    // A failed request books a row with no token, and the cost model refuses a model it has no weight for before it
    // reads the usage: such a row would null a priced hour for a charge of nothing.
    if tokens_of(usage) == 0 {
        return None;
    }
    let priced = price_row(prices, tables, &key, usage);
    let (equivalent, shares) = match key.funding {
        // The share fold's map: a tier the cost revision does not size keys every window the model draws unpriced,
        // while a free call spends no window, so it leaves out a window where its tier does not size it.
        Funding::Plan => (priced.equivalent, priced.plan_shares(&key)),
        // Ahead of the model's weights: a dollar-billed row prices in dollars whatever the model weighs it at, so the
        // zero share rests on the tier alone. An api_key account has no window to share.
        funding => (
            Some(0.0),
            key.tier
                .filter(|_| funding != Funding::ApiKey)
                .map(|tier| free_shares(tables, key.entrypoint, tier, key.model, key.at)),
        ),
    };
    Some(RequestPrice {
        funding: key.funding,
        usd: priced.usd.as_ref().map_or(0.0, CostSplit::total) + search_fee(prices, &key, searches),
        equivalent,
        shares,
    })
}

/// Every bucket of `[first, last)`, empty, each holding every tier of `tiers`. Ceiling, not floor: `last` is only
/// rounded up to the hour (`hour_ceil`), so a 6-hour or daily bucket can leave a trailing partial bucket, which is a
/// point of its own.
fn empty_burn_sums(
    first: i64,
    last: i64,
    bucket_seconds: i64,
    tiers: &BTreeSet<&str>,
) -> Vec<BurnSums> {
    bucket_starts(first, last, bucket_seconds)
        .map(|at| BurnSums {
            at: at * 1_000,
            tiers: tiers
                .iter()
                .map(|tier| (tier.to_string(), TierSums::default()))
                .collect(),
            ..BurnSums::default()
        })
        .collect()
}

/// The plan tiers a burn answer keys its figures by: each key of a loaded cost revision's base `capacity` map, a tier
/// sized on no window among them, read once per read so every point holds the same keys whatever revision priced it.
fn burn_tiers(tables: &PlanTables) -> BTreeSet<&str> {
    tables
        .revisions
        .iter()
        .flat_map(|revision| revision.capacity.keys())
        .map(String::as_str)
        .collect()
}

/// The burn series of every group under `group_by`, any dimension `GroupBy` names, within `filter`'s scopes, read
/// through `read_pages_with_sides` and priced into the group's buckets as the pages arrive: each group's points are
/// priced from that group's rows alone, the shares answered where each group holds one account's rows. A group is
/// answered where a row of the range itself holds a token, and the read reaches back to the first bucket's edge, which
/// may start before it. Each group carries the unit its rows' recorded funding names, as `BurnGroup::finish` reads it.
/// The sides of each boundary hour load with the page that holds that hour, on that page's snapshot, so each request
/// of such an hour prices at the entries in force when it arrived. A filter whose keys name no lifetime answers no
/// group.
#[allow(clippy::too_many_arguments)]
pub async fn burn_groups_paged(
    db: &Arc<LedgerDb>,
    tables: &PlanTables,
    prices: &PriceRevisions,
    filter: &SeriesFilter,
    group_by: GroupBy,
    live: &LiveKeys,
    agent_groups: &[String],
    now: i64,
) -> Result<Vec<(String, BurnUnit, Vec<BurnPoint>)>, LedgerError> {
    let shares = holds_one_account(group_by, &filter.accounts);
    let grouping = Grouping {
        agent_groups,
        by: group_by,
        live,
    };
    let (first, last) = bucket_range(filter)?;
    let from_hour = hour_of(filter.from);
    let Some(keys) = key_selectors(&filter.keys, live) else {
        return Ok(Vec::new());
    };
    let select = RollupSelect {
        pools: filter.pools.clone(),
        accounts: filter.accounts.clone(),
        keys,
        ..RollupSelect::default()
    };
    let mut groups: BTreeMap<String, BurnGroup> = BTreeMap::new();
    let tiers = burn_tiers(tables);
    read_pages_with_sides(
        db,
        &select,
        prices,
        &tables.revisions,
        first,
        last,
        |row, sides| {
            let group = groups
                .entry(grouping.group_of(row))
                .or_insert_with(|| BurnGroup::new(first, last, filter.bucket_seconds, &tiers));
            // A token is what `price_request` prices, whatever the tables then answer, so a group whose model has no
            // weight stays and reads unpriced.
            if tokens_of(row.usage()) > 0 {
                group.held |= row.hour >= from_hour && row.hour < last;
                group.plan_funded |= row.funding_kind() == Funding::Plan;
            }
            let Some(point) = bucket_slot(&mut group.sums, first, filter.bucket_seconds, row.hour)
            else {
                return;
            };
            // The rollup keeps no completion, so the key reads the band at the row's hour.
            for part in row_parts(row, sides) {
                price_usage(
                    point,
                    prices,
                    tables,
                    row.price_key(part.at, now),
                    part.counts.usage,
                    part.counts.searches,
                    shares,
                );
            }
        },
    )
    .await?;
    Ok(groups
        .into_iter()
        .filter_map(|(id, group)| {
            let (unit, points) = group.finish()?;
            Some((id, unit, points))
        })
        .collect())
}

/// One group's or session's burn buckets as its rows or attempts price in, whether one of the range itself holds a
/// token, and whether one with a token is plan-funded.
struct BurnGroup {
    sums: Vec<BurnSums>,
    held: bool,
    plan_funded: bool,
}

impl BurnGroup {
    fn new(first: i64, last: i64, bucket_seconds: i64, tiers: &BTreeSet<&str>) -> BurnGroup {
        BurnGroup {
            sums: empty_burn_sums(first, last, bucket_seconds, tiers),
            held: false,
            plan_funded: false,
        }
    }

    /// The unit and the points, `None` unless a row or attempt of the range itself holds a token. The unit is the one
    /// the recorded funding names, for a reader whose registry no longer holds the group's account: the window share
    /// where one that holds a token was plan-funded, dollars where every such one was billed.
    fn finish(self) -> Option<(BurnUnit, Vec<BurnPoint>)> {
        let unit = if self.plan_funded {
            BurnUnit::WindowShare
        } else {
            BurnUnit::Usd
        };
        self.held
            .then(|| (unit, self.sums.into_iter().map(BurnSums::point).collect()))
    }
}

/// The cache-write tokens the account rollups booked as a rewrite, per bucket; the bucket's `at` is
/// milliseconds, like `BurnPoint.at`. The sums are SQLite's, so the read decodes no account row.
pub fn rewrite_series(
    conn: &Connection,
    filter: &SeriesFilter,
) -> Result<Vec<(i64, u64)>, LedgerError> {
    let (first, last) = bucket_range(filter)?;
    let mut args: Vec<rusqlite::types::Value> = vec![hour_of(filter.from).into(), last.into()];
    let mut clauses = vec!["hour >= ?1 AND hour < ?2".to_string()];
    in_list("account_id", &filter.accounts, &mut args, &mut clauses);
    let mut stmt = conn.prepare(&format!(
        "SELECT hour, SUM(rewrite_tokens) FROM account_rollups_hourly WHERE {} GROUP BY hour",
        clauses.join(" AND ")
    ))?;
    let hours = stmt
        .query_map(params_from_iter(args), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as u64))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut points: Vec<(i64, u64)> = bucket_starts(first, last, filter.bucket_seconds)
        .map(|at| (at * 1_000, 0))
        .collect();
    for (hour, tokens) in hours {
        if let Some(point) = bucket_slot(&mut points, first, filter.bucket_seconds, hour) {
            point.1 += tokens;
        }
    }
    Ok(points)
}

/// `held_series`'s statement and its binds over the hours `[first, last)`, spelled once so the plan test explains the
/// statement the read runs.
fn held_series_statement(
    filter: &SeriesFilter,
    first: i64,
    last: i64,
) -> (String, Vec<rusqlite::types::Value>) {
    let mut args: Vec<rusqlite::types::Value> = vec![first.into(), last.into()];
    let mut clauses = vec!["hour >= ?1 AND hour < ?2".to_string()];
    pool_term(&filter.pools, &filter.accounts, &mut args, &mut clauses);
    in_list("account_id", &filter.accounts, &mut args, &mut clauses);
    (
        format!(
            "SELECT hour, SUM(slow_down_held_ms), SUM(slow_down_held) FROM rollups_hourly WHERE {} GROUP BY hour",
            clauses.join(" AND ")
        ),
        args,
    )
}

/// The slow-down's held time per bucket over the filter's pools and accounts: `(at, held_ms, requests)`, the hourly
/// rollups' slow-down waits summed and the requests that waited, the bucket's `at` in milliseconds as `rewrite_series`
/// answers it. The sums are SQLite's, so the read carries no row of the table into memory.
pub fn held_series(
    conn: &Connection,
    filter: &SeriesFilter,
) -> Result<Vec<(i64, u64, u64)>, LedgerError> {
    let (first, last) = bucket_range(filter)?;
    let (sql, args) = held_series_statement(filter, hour_of(filter.from), last);
    let mut stmt = conn.prepare(&sql)?;
    let hours = stmt
        .query_map(params_from_iter(args), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut points: Vec<(i64, u64, u64)> = bucket_starts(first, last, filter.bucket_seconds)
        .map(|at| (at * 1_000, 0, 0))
        .collect();
    for (hour, held_ms, requests) in hours {
        if let Some(point) = bucket_slot(&mut points, first, filter.bucket_seconds, hour) {
            point.1 += held_ms;
            point.2 += requests;
        }
    }
    Ok(points)
}

/// The moves of the range by reason, then by destination fit (`ending`, `fits`, `least_bad`, `rewrite_only`, `spent`,
/// `unknown`), from the rollups' `{reason}/{fit}` key, so a chart can split each reason by its own fits. A key without
/// `/` reads fit `unknown`.
pub fn moves_by_reason_and_fit(
    conn: &Connection,
    filter: &SeriesFilter,
) -> Result<BTreeMap<String, BTreeMap<String, u64>>, LedgerError> {
    let (from_hour, to_hour) = rollup_hours(filter)?;
    let mut args: Vec<rusqlite::types::Value> = vec![from_hour.into(), to_hour.into()];
    let mut clauses = vec!["hour >= ?1 AND hour < ?2 AND migrations_json != '{}'".to_string()];
    in_list("account_id", &filter.accounts, &mut args, &mut clauses);
    let mut stmt = conn.prepare(&format!(
        "SELECT migrations_json FROM account_rollups_hourly WHERE {}",
        clauses.join(" AND ")
    ))?;
    let rows = stmt
        .query_map(params_from_iter(args), |r| {
            Ok(
                serde_json::from_str::<BTreeMap<String, u64>>(r.get_ref(0)?.as_str()?)
                    .unwrap_or_default(),
            )
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for migrations in &rows {
        for (key, count) in migrations {
            let (reason, fit) = key.split_once('/').unwrap_or((key, "unknown"));
            *out.entry(reason.to_string())
                .or_default()
                .entry(fit.to_string())
                .or_default() += count;
        }
    }
    Ok(out)
}

/// One routing condition the hourly fold wrote: the kind, its subject, the oldest qualifying event's time (for
/// `slowed_long` the own start of the oldest span counted, for `meter_drift` the `window_end` of the oldest off
/// window, at most the fold's instant), the count and the kind's detail. `pool_id` is the pool the condition's events
/// name, which an account's `slowed_long` carries as the pool of its newest span, and null for an account's condition
/// whose events name none.
#[derive(Clone, Debug, PartialEq)]
pub struct RoutingCondition {
    pub kind: RoutingKind,
    pub subject_kind: String,
    pub subject_id: String,
    pub pool_id: Option<String>,
    pub since: i64,
    pub count: u64,
    pub detail: Value,
    pub computed_at: i64,
}

/// Every row of `routing_conditions`, by kind and subject: what the last fold found over its trailing day and in the
/// newest reconciled windows. A row whose word names no kind is skipped.
pub fn routing_conditions(conn: &Connection) -> Result<Vec<RoutingCondition>, LedgerError> {
    let mut stmt = conn.prepare(
        "SELECT kind, subject_kind, subject_id, pool_id, since, count, detail_json, computed_at \
         FROM routing_conditions ORDER BY kind, subject_kind, subject_id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            let Some(kind) = RoutingKind::parse(&r.get::<_, String>(0)?) else {
                return Ok(None);
            };
            Ok(Some(RoutingCondition {
                kind,
                subject_kind: r.get(1)?,
                subject_id: r.get(2)?,
                pool_id: r.get(3)?,
                since: r.get(4)?,
                count: clamped_count(r, 5)?,
                detail: detail_json(Some(&r.get::<_, String>(6)?)),
                computed_at: r.get(7)?,
            }))
        })?
        .filter_map(Result::transpose)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// How many sessions `session_burn_series` answers: the burn chart's own row cap, so a busy range's read stays
/// bounded by a caller-independent constant rather than the range's size.
const SESSION_BURN_LIMIT: usize = 20;

/// `top_sessions_by_tokens`' statement and its binds, spelled once so the plan test explains the statement the read
/// runs. A request is admitted within an hour of any attempt's start, so the request's own index carries the range.
/// The index is named: without statistics, as on a fresh file, SQLite prices a scan of every attempt below this range
/// search. Named accounts rank by their own attempts alone, the attempts the series then prices, and the unary plus
/// keeps them off the attempts' account index so the requests' range stays the outer loop. Named keys and pools rank
/// by their own requests alone, as `session_scope` binds them. Each attempt adds the tokens of its advisor turns, one
/// seek of the key of `attempt_iterations` per attempt, so the ranking counts what the series prices.
fn top_sessions_statement(
    from: i64,
    to: i64,
    limit: usize,
    accounts: &[String],
    keys: &[KeySelector],
    pools: &[String],
) -> (String, Vec<rusqlite::types::Value>) {
    let mut bind = vec![
        rusqlite::types::Value::Integer(from),
        rusqlite::types::Value::Integer(to),
        rusqlite::types::Value::Integer(limit as i64),
    ];
    let mut clauses = Vec::new();
    in_list("+a.account_id", accounts, &mut bind, &mut clauses);
    session_scope(keys, pools, &mut bind, &mut clauses);
    let named: String = clauses.iter().map(|c| format!(" AND {c}")).collect();
    let sql = format!(
        "SELECT r.session_id FROM attempts a \
         JOIN requests r INDEXED BY requests_received ON r.id = a.request_id \
         WHERE r.session_id IS NOT NULL AND a.started_at >= ?1 AND a.started_at < ?2 \
         AND r.received_at >= ?1 - {HOUR_MS} AND r.received_at < ?2{named} \
         GROUP BY r.session_id \
         ORDER BY SUM(COALESCE(a.input_tokens, 0) + COALESCE(a.cache_read_tokens, 0) \
             + COALESCE(a.cache_write_5m_tokens, 0) + COALESCE(a.cache_write_1h_tokens, 0) \
             + COALESCE(a.output_tokens, 0) \
             + (SELECT COALESCE(SUM(i.input_tokens + i.cache_read_tokens \
                 + i.cache_write_5m_tokens + i.cache_write_1h_tokens + i.output_tokens), 0) \
                 FROM attempt_iterations i \
                 WHERE i.request_id = a.request_id AND i.attempt = a.attempt)) DESC, r.session_id \
         LIMIT ?3"
    );
    (sql, bind)
}

/// The session burn statements' clauses on the named keys and pools, read off the request row, which stores NULL for
/// the reserved id where the rollups store the id itself. The attempt row carries no key, so the key clause's bare
/// columns name the request's.
fn session_scope(
    keys: &[KeySelector],
    pools: &[String],
    args: &mut Vec<rusqlite::types::Value>,
    clauses: &mut Vec<String>,
) {
    key_clause(keys, true, args, clauses);
    in_list_or_null("r.pool_id", pools, args, clauses);
}

/// The `limit` sessions with the most tokens over `[from, to)` on `accounts`, `keys` and `pools` (each list reads
/// every one when empty), ranked in SQL rather than in memory, so a caller never reads an attempt row belonging to a
/// session it will not answer.
fn top_sessions_by_tokens(
    conn: &Connection,
    from: i64,
    to: i64,
    limit: usize,
    accounts: &[String],
    keys: &[KeySelector],
    pools: &[String],
) -> Result<Vec<String>, LedgerError> {
    let (sql, bind) = top_sessions_statement(from, to, limit, accounts, keys, pools);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(bind), |row| row.get::<_, String>(0))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(LedgerError::from)
}

/// The columns of `attempts a JOIN requests r` an attempt is priced from, in the order `PricedAttempt::read` reads
/// them. The completion is aliased `completed`, so a statement's `WHERE` can bound it.
pub(crate) const PRICED_ATTEMPT_COLUMNS: &str =
    "COALESCE(a.finished_at, r.finished_at, a.started_at) AS completed, r.canonical_model, \
     a.input_tokens, a.cache_read_tokens, a.cache_write_5m_tokens, a.cache_write_1h_tokens, a.output_tokens, \
     r.received_at, a.speed, a.account_kind, a.overage_in_use, a.tier, r.client, r.classifier, a.usage_based, \
     a.web_search_requests";

/// One attempt's facts toward the share and the dollars it is priced at, read off its attempt and request rows.
#[derive(Debug)]
pub(crate) struct PricedAttempt {
    /// Milliseconds: the attempt's completion, `attempts.finished_at`, else the request's, where the meter charges
    /// it; the band that prices it is read here.
    completed_at: i64,
    canonical_model: String,
    usage: PinUsage,
    /// Milliseconds, `requests.received_at`: the instant that names the revisions the attempt's dollars and shares
    /// read and the threshold its band reads.
    received_at: i64,
    /// `attempts.speed`, the speed the answer reported.
    speed: Option<String>,
    /// `attempts.account_kind`, `attempts.usage_based` and `attempts.overage_in_use`, the three facts beside the speed
    /// that say who paid.
    account_kind: String,
    usage_based: bool,
    overage_in_use: Option<bool>,
    /// `attempts.tier`, the account tier the attempt recorded at its landing.
    tier: Option<String>,
    /// `requests.client`, `None` on a row from before the column existed.
    client: Option<String>,
    /// `requests.classifier`, `None` for a request the marker did not hold and on a row from before the column.
    classifier: Option<String>,
    /// `attempts.web_search_requests`.
    searches: u64,
}

impl PricedAttempt {
    // Offsets past `first` of each column of `PRICED_ATTEMPT_COLUMNS`, so both its readers name one place. `TOKENS`
    // is the first of the five counts: input, cache read, both writes and output.
    const COMPLETED: usize = 0;
    const MODEL: usize = 1;
    const TOKENS: usize = 2;
    const RECEIVED_AT: usize = 7;
    const SPEED: usize = 8;
    const ACCOUNT_KIND: usize = 9;
    const OVERAGE_IN_USE: usize = 10;
    const TIER: usize = 11;
    const CLIENT: usize = 12;
    const CLASSIFIER: usize = 13;
    const USAGE_BASED: usize = 14;
    const SEARCHES: usize = 15;

    /// The attempt from `PRICED_ATTEMPT_COLUMNS` read from column `first` on, a missing or negative count read as
    /// zero.
    pub(crate) fn read(row: &Row, first: usize) -> rusqlite::Result<PricedAttempt> {
        let count = |at: usize| -> rusqlite::Result<u64> {
            Ok(row.get::<_, Option<i64>>(first + at)?.unwrap_or(0).max(0) as u64)
        };
        Ok(PricedAttempt {
            completed_at: row.get(first + Self::COMPLETED)?,
            canonical_model: row.get(first + Self::MODEL)?,
            usage: PinUsage {
                input: count(Self::TOKENS)?,
                cache_read: count(Self::TOKENS + 1)?,
                write_5m: count(Self::TOKENS + 2)?,
                write_1h: count(Self::TOKENS + 3)?,
                output: count(Self::TOKENS + 4)?,
            },
            received_at: row.get(first + Self::RECEIVED_AT)?,
            speed: row.get(first + Self::SPEED)?,
            account_kind: row.get(first + Self::ACCOUNT_KIND)?,
            overage_in_use: row.get(first + Self::OVERAGE_IN_USE)?,
            tier: row.get(first + Self::TIER)?,
            client: row.get(first + Self::CLIENT)?,
            classifier: row.get(first + Self::CLASSIFIER)?,
            usage_based: row.get(first + Self::USAGE_BASED)?,
            searches: count(Self::SEARCHES)?,
        })
    }

    /// The key and the usage `price_usage` prices the attempt at, `now` the read's instant. The attempt's revision is
    /// its request's, and its band the completion's, where the meter charges it.
    pub(crate) fn usage(&self, prices: &PriceRevisions, now: i64) -> (RowKey<'_>, PinUsage) {
        let speed = self.speed.as_deref();
        let facts = AttemptFacts {
            model: &self.canonical_model,
            client: self.client.as_deref(),
            classifier: self.classifier.as_deref(),
            received_at: self.received_at,
            completed_at: self.completed_at,
            speed,
            funding: funding_of(
                AccountKind::parse(&self.account_kind),
                self.usage_based,
                self.overage_in_use,
                Speed::of(speed),
            ),
            tier: self.tier.as_deref(),
            usage: self.usage,
        };
        (
            facts.key(prices.in_force(self.received_at), now),
            self.usage,
        )
    }
}

/// One attempt toward a session's burn series: the rollups carry no session dimension, so this reads the request and
/// attempt rows directly, for the given sessions alone.
struct SessionAttempt {
    session_id: String,
    account_id: String,
    /// Milliseconds, `attempts.started_at`: the bucket the attempt lands in.
    at: i64,
    priced: PricedAttempt,
    /// The advisor turns of the attempt's answer, whose counts stand beside the attempt's own.
    iterations: Vec<IterationRecord>,
}

/// `read_session_attempts`' statement for `sessions` ids and its binds, spelled once so the plan test explains the
/// statement the read runs. A request is admitted within an hour of any attempt's start, so the request's own index
/// carries the range. The named keys and pools price their own requests' attempts alone, as `session_scope` binds them.
/// The index is named: under statistics a named key that holds most requests draws the planner to `requests_key`,
/// which reads that key's whole range for the rows of twenty sessions.
fn session_attempts_statement(
    from: i64,
    to: i64,
    sessions: &[String],
    keys: &[KeySelector],
    pools: &[String],
) -> (String, Vec<rusqlite::types::Value>) {
    let placeholders = sessions.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let mut bind: Vec<rusqlite::types::Value> = sessions
        .iter()
        .map(|s| rusqlite::types::Value::Text(s.clone()))
        .collect();
    bind.push(rusqlite::types::Value::Integer(from));
    bind.push(rusqlite::types::Value::Integer(to));
    bind.push(rusqlite::types::Value::Integer(from - HOUR_MS));
    bind.push(rusqlite::types::Value::Integer(to));
    // The scope's numbered marks follow every bare one, which SQLite numbers in the order they appear.
    let mut clauses = Vec::new();
    session_scope(keys, pools, &mut bind, &mut clauses);
    let scoped: String = clauses.iter().map(|c| format!(" AND {c}")).collect();
    let sql = format!(
        "SELECT r.session_id, a.account_id, a.started_at, a.request_id, a.attempt, {PRICED_ATTEMPT_COLUMNS} \
         FROM attempts a JOIN requests r INDEXED BY requests_session ON r.id = a.request_id \
         WHERE r.session_id IN ({placeholders}) AND a.started_at >= ? AND a.started_at < ? \
         AND r.received_at >= ? AND r.received_at < ?{scoped}"
    );
    (sql, bind)
}

fn read_session_attempts(
    conn: &Connection,
    from: i64,
    to: i64,
    sessions: &[String],
    keys: &[KeySelector],
    pools: &[String],
) -> Result<Vec<SessionAttempt>, LedgerError> {
    if sessions.is_empty() {
        return Ok(Vec::new());
    }
    let (sql, bind) = session_attempts_statement(from, to, sessions, keys, pools);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt
        .query_map(params_from_iter(bind), |row| {
            Ok((
                SessionAttempt {
                    session_id: row.get(0)?,
                    account_id: row.get(1)?,
                    at: row.get(2)?,
                    priced: PricedAttempt::read(row, 5)?,
                    iterations: Vec::new(),
                },
                (row.get::<_, String>(3)?, row.get::<_, u32>(4)?),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let ids: Vec<String> = rows
        .iter()
        .map(|(_, (request_id, _))| request_id.clone())
        .collect();
    let mut turns = HashMap::new();
    for chunk in ids.chunks(SIDE_CHUNK) {
        turns.extend(iterations_of(conn, chunk)?);
    }
    Ok(rows
        .into_iter()
        .map(|(mut attempt, key)| {
            attempt.iterations = turns.remove(&key).unwrap_or_default();
            attempt
        })
        .collect())
}

/// The key the session reads name a session by, its totals' rows and its figures alike.
pub use phoebis_store::SessionRowKey as SessionSpendKey;

/// The request half of the session reads, ahead of `PRICED_ATTEMPT_COLUMNS`, in the order `session_request_of` reads
/// them.
const SESSION_SPEND_COLUMNS: &str =
    "r.session_id, r.key_id, r.key_generation, r.id, r.agent_id, r.agent_type, \
     r.user_agent, r.request_class, a.account_id, r.kind, r.refused, r.requested_speed, \
     r.presented_retired, r.rotation_at, a.attempt";

/// The column `PRICED_ATTEMPT_COLUMNS` starts at in the session reads.
const SESSION_SPEND_PRICED_FROM: usize = column_count(SESSION_SPEND_COLUMNS);

/// How many columns a comma-separated list names: its commas plus one. A column expression of the list holds no comma,
/// since the count reads the commas.
const fn column_count(columns: &str) -> usize {
    let bytes = columns.as_bytes();
    let (mut count, mut i) = (1, 0);
    while i < bytes.len() {
        if bytes[i] == b',' {
            count += 1;
        }
        i += 1;
    }
    count
}

/// The join of request `r`'s serving attempt as `a`, its last by number, the attempt the landing takes the row's
/// serving facts from. The session reads join that attempt's own row, since its price reads members the request row
/// does not carry: the completion, the two cache writes apart, the account kind, the overage flag, the tier and the
/// usage-based class.
pub(crate) const SERVING_ATTEMPT_JOIN: &str =
    "LEFT JOIN attempts a ON a.request_id = r.id AND a.attempt = \
    (SELECT a.attempt FROM attempts a WHERE a.request_id = r.id ORDER BY a.attempt DESC LIMIT 1)";

/// The statement of a session's totals summed from its requests, the fill's and a reader's for a session with no mark,
/// for one chunk of named sessions: every request of each under its key lifetime, a refused one with its flag, with its
/// serving attempt, seeking the session index per named session as the identities read does, each session's rows
/// oldest first. The key and its generation scope the rows, as `session_identities_statement` scopes its own. The
/// named sessions hold the outer loop through `CROSS JOIN`: the session index yields the order the statement sorts by,
/// and on statistics that make a session look large the planner would walk the whole index in that order to spare the
/// sort.
pub(crate) fn session_spend_of_statement(
    sessions: &[SessionSpendKey],
) -> (String, Vec<rusqlite::types::Value>) {
    let (named, binds) = named_sessions(sessions);
    let sql = format!(
        "WITH {named} \
         SELECT {SESSION_SPEND_COLUMNS}, {PRICED_ATTEMPT_COLUMNS} \
         FROM named n CROSS JOIN requests r INDEXED BY requests_session ON r.session_id = n.session_id \
         AND r.key_id = n.key_id AND r.key_generation = n.key_generation \
         {SERVING_ATTEMPT_JOIN} \
         ORDER BY r.session_id, r.received_at, r.id"
    );
    (sql, binds)
}

/// The stored sums rows of one chunk of named sessions, each row's key ahead of its columns, one seek of the table's
/// key per named session. The named sessions hold the outer loop through `CROSS JOIN`, since on statistics that make
/// the table look small the planner would walk it and look each row up among the named sessions.
pub(crate) fn session_sums_statement(
    sessions: &[SessionSpendKey],
) -> (String, Vec<rusqlite::types::Value>) {
    let (named, binds) = named_sessions(sessions);
    let sql = format!(
        "WITH {named} \
         SELECT n.key_id, n.key_generation, n.session_id, {SESSION_SUMS_COLUMNS} \
         FROM named n CROSS JOIN session_sums s ON s.key_id = n.key_id \
         AND s.key_generation = n.key_generation AND s.session_id = n.session_id"
    );
    (sql, binds)
}

/// `session_sums_statement`'s read of `session_facts`, the agent id ahead of the facts' columns.
pub(crate) fn session_facts_statement(
    sessions: &[SessionSpendKey],
) -> (String, Vec<rusqlite::types::Value>) {
    let (named, binds) = named_sessions(sessions);
    let sql = format!(
        "WITH {named} \
         SELECT n.key_id, n.key_generation, n.session_id, s.agent_id, {SESSION_FACTS_COLUMNS} \
         FROM named n CROSS JOIN session_facts s ON s.key_id = n.key_id \
         AND s.key_generation = n.key_generation AND s.session_id = n.session_id"
    );
    (sql, binds)
}

/// The columns of `session_spend_of_statement` for one session's requests received in the hour that starts at `hour`
/// (seconds), through the session index, oldest first.
pub(crate) fn session_hour_statement(
    key: &SessionSpendKey,
    hour: i64,
) -> (String, Vec<rusqlite::types::Value>) {
    let sql = format!(
        "SELECT {SESSION_SPEND_COLUMNS}, {PRICED_ATTEMPT_COLUMNS} \
         FROM requests r INDEXED BY requests_session \
         {SERVING_ATTEMPT_JOIN} \
         WHERE r.session_id = ?1 AND r.key_id = ?2 AND r.key_generation = ?3 \
         AND r.received_at >= ?4 AND r.received_at < ?5 \
         ORDER BY r.received_at, r.id"
    );
    let binds = vec![
        rusqlite::types::Value::Text(key.session_id.clone()),
        rusqlite::types::Value::Text(key.key_id.clone()),
        rusqlite::types::Value::Integer(key.key_generation),
        rusqlite::types::Value::Integer(hour * 1_000),
        rusqlite::types::Value::Integer(hour * 1_000 + HOUR_MS),
    ];
    (sql, binds)
}

/// The requests a statement of `session_spend_of_statement`'s columns answers, as a session's totals read them, each
/// serving attempt with its advisor turns. A missing token count stays `None`, since a serving attempt that answered
/// with none files under the standard band and the asked speed.
pub(crate) fn session_requests_of(
    conn: &Connection,
    sql: &str,
    binds: Vec<rusqlite::types::Value>,
) -> Result<Vec<SessionRequest>, LedgerError> {
    let mut stmt = conn.prepare_cached(sql)?;
    let rows = stmt
        .query_map(params_from_iter(binds), session_request_of)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let served: Vec<String> = rows
        .iter()
        .filter(|(request, attempt)| request.serving.is_some() && attempt.is_some())
        .map(|(request, _)| request.id.clone())
        .collect();
    let mut turns = HashMap::new();
    for chunk in served.chunks(SIDE_CHUNK) {
        turns.extend(iterations_of(conn, chunk)?);
    }
    let mut requests = Vec::new();
    for (mut request, attempt) in rows {
        if let (Some(serving), Some(attempt)) = (request.serving.as_mut(), attempt) {
            serving.iterations = turns
                .remove(&(request.id.clone(), attempt))
                .unwrap_or_default();
        }
        requests.push(request);
    }
    Ok(requests)
}

/// The request of one row of the session reads, with its serving attempt's number, `None` for a request no attempt
/// served.
fn session_request_of(row: &Row) -> rusqlite::Result<(SessionRequest, Option<u32>)> {
    let first = SESSION_SPEND_PRICED_FROM;
    let tokens = |i: usize| -> rusqlite::Result<Option<u64>> {
        Ok(row
            .get::<_, Option<i64>>(first + PricedAttempt::TOKENS + i)?
            .map(|n| n.max(0) as u64))
    };
    let serving = match row.get::<_, Option<String>>(8)? {
        Some(account_id) => {
            let counts = [tokens(0)?, tokens(1)?, tokens(2)?, tokens(3)?, tokens(4)?];
            Some(Serving {
                account_id,
                account_kind: AccountKind::parse(
                    &row.get::<_, String>(first + PricedAttempt::ACCOUNT_KIND)?,
                ),
                usage_based: row.get(first + PricedAttempt::USAGE_BASED)?,
                overage_in_use: row.get(first + PricedAttempt::OVERAGE_IN_USE)?,
                speed: row.get(first + PricedAttempt::SPEED)?,
                tier: row.get(first + PricedAttempt::TIER)?,
                completed_at: row.get(first + PricedAttempt::COMPLETED)?,
                answered: counts.iter().any(Option::is_some),
                usage: PinUsage {
                    input: counts[0].unwrap_or(0),
                    cache_read: counts[1].unwrap_or(0),
                    write_5m: counts[2].unwrap_or(0),
                    write_1h: counts[3].unwrap_or(0),
                    output: counts[4].unwrap_or(0),
                },
                web_search_requests: row
                    .get::<_, Option<i64>>(first + PricedAttempt::SEARCHES)?
                    .map_or(0, |n| n.max(0) as u64),
                // The turns stand in `attempt_iterations`, which `session_requests_of` reads behind the row.
                iterations: Vec::new(),
            })
        }
        None => None,
    };
    let request = SessionRequest {
        key: Some(SessionSpendKey {
            key_id: row.get(1)?,
            key_generation: row.get(2)?,
            session_id: row.get(0)?,
        }),
        id: row.get(3)?,
        agent_id: row.get(4)?,
        agent_type: row.get(5)?,
        user_agent: row.get(6)?,
        request_class: row.get(7)?,
        kind: row.get(9)?,
        refused: row.get(10)?,
        canonical_model: row.get(first + PricedAttempt::MODEL)?,
        received_at: row.get(first + PricedAttempt::RECEIVED_AT)?,
        client: row.get(first + PricedAttempt::CLIENT)?,
        classifier: row.get(first + PricedAttempt::CLASSIFIER)?,
        requested_speed: row.get(11)?,
        presented_retired: row.get(12)?,
        rotation_at: row.get(13)?,
        serving,
    };
    Ok((request, row.get(14)?))
}

/// The twenty sessions with the most tokens over the filter's range, each priced per bucket the way
/// `burn_groups_paged` prices an account row, save that an attempt lands in the bucket it started in, reads the band
/// at its completion and prices under the account tier it recorded. A session can move between accounts, so its shares
/// are answered where the filter names one account, whose attempts alone the series then holds. Named keys and pools
/// rank and price their own requests alone, and a session is answered where an attempt of the range itself holds a
/// token, as `burn_groups_paged` answers a group, with the unit its attempts' recorded funding names. Each tier's
/// figures divide by its capacity under the revision in force at the attempt's receipt. One pass over the range's
/// attempts: each lands in its bucket by index, rather than every session re-scanning every attempt for every bucket.
/// An attempt's advisor turns rank and price with it, each turn under its own model and the band of its own prompt with
/// the attempt's funding, speed and tier, as a session's sums price them.
pub fn session_burn_series(
    conn: &Connection,
    tables: &PlanTables,
    prices: &PriceRevisions,
    filter: &SeriesFilter,
    live: &LiveKeys,
    now: i64,
) -> Result<Vec<(String, BurnUnit, Vec<BurnPoint>)>, LedgerError> {
    on_one_snapshot(conn, |conn| {
        let shares = names_one_account(&filter.accounts);
        let (first, last) = bucket_range(filter)?;
        let from_hour = hour_of(filter.from);
        let Some(keys) = key_selectors(&filter.keys, live) else {
            return Ok(Vec::new());
        };
        // The ranking counts the attempts the gate below counts, so a session whose tokens lie in the first bucket's
        // reach-back alone takes none of the slots, while the attempts read keeps the reach-back in the first point.
        let (start, end) = request_bounds(filter.from, filter.to);
        let sessions = top_sessions_by_tokens(
            conn,
            start,
            end,
            SESSION_BURN_LIMIT,
            &filter.accounts,
            &keys,
            &filter.pools,
        )?;
        if sessions.is_empty() {
            return Ok(Vec::new());
        }
        let tiers = burn_tiers(tables);
        let mut by_session: HashMap<String, BurnGroup> = sessions
            .iter()
            .map(|id| {
                (
                    id.clone(),
                    BurnGroup::new(first, last, filter.bucket_seconds, &tiers),
                )
            })
            .collect();
        let attempts = read_session_attempts(
            conn,
            first * 1_000,
            last * 1_000,
            &sessions,
            &keys,
            &filter.pools,
        )?;
        for a in attempts {
            if !filter.accounts.is_empty() && !filter.accounts.contains(&a.account_id) {
                continue;
            }
            let Some(group) = by_session.get_mut(&a.session_id) else {
                continue;
            };
            let bucket_at = a.at / 1_000;
            // The last bucket can reach past `last`, and an attempt there falls outside the range.
            if bucket_at >= last {
                continue;
            }
            let Some(point) = bucket_slot(&mut group.sums, first, filter.bucket_seconds, bucket_at)
            else {
                continue;
            };
            // `price_usage` leaves the point as it is for an attempt with no token, so its band is never read.
            if tokens_of(a.priced.usage) == 0 {
                continue;
            }
            let (key, usage) = a.priced.usage(prices, now);
            group.held |= bucket_at >= from_hour;
            group.plan_funded |= key.funding == Funding::Plan;
            // A session's spend counts the fee of the searches its sums keep, so its burn counts it too: the attempt's
            // own row takes the attempt's searches and each advisor turn none, since the attempt reports them once.
            price_usage(point, prices, tables, key, usage, a.priced.searches, shares);
            for turn in &a.iterations {
                let usage = turn.usage();
                let turn_key = RowKey {
                    model: &turn.canonical_model,
                    band: prices
                        .in_force(key.at)
                        .band_of(&turn.canonical_model, usage.prompt_tokens()),
                    ..key
                };
                price_usage(point, prices, tables, turn_key, usage, 0, shares);
            }
        }
        Ok(sessions
            .into_iter()
            .filter_map(|id| {
                let (unit, points) = by_session.remove(&id)?.finish()?;
                Some((id, unit, points))
            })
            .collect())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::plan_drift::{plan, seeded, seeks, walks, FROM, KEY_GENERATION, TO};
    use crate::plan::entrypoint_of_client;
    use crate::pricing::effective_instant;
    use crate::test_tables::{plan_of, plan_under};

    /// A pool alone binds no leading column the hour range would not serve better: the member index would walk the
    /// pool's whole retention before the hour filter, so the held time's hour range stays the outer search.
    #[test]
    fn the_pool_only_held_series_searches_the_hour_range_off_the_member_index() {
        let filter = SeriesFilter {
            pools: vec!["p".into()],
            ..SeriesFilter::default()
        };
        let (sql, binds) = held_series_statement(&filter, 0, 3_600);
        let plan = plan_of(&sql, binds);
        assert!(
            plan.iter()
                .any(|step| step.starts_with("SEARCH rollups_hourly")
                    && step.contains("hour>?")
                    && step.contains("hour<?")),
            "{plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|step| step.contains("rollups_hourly_member")),
            "{plan:?}"
        );
    }

    /// The index and its column hold the letters of `requests`, so a step names the table by the plan's second word.
    #[test]
    fn the_activity_read_behind_an_ended_fill_seeks_the_facts_index_and_names_no_request_row() {
        let plan = plan_of(
            &session_activity_statement(true),
            vec![rusqlite::types::Value::from(0_i64)],
        );
        assert!(
            plan.iter().any(|step| step
                .starts_with("SEARCH session_facts USING INDEX session_facts_last_request")),
            "{plan:?}"
        );
        assert!(
            !plan
                .iter()
                .any(|step| matches!(step.split(' ').nth(1), Some("requests" | "r"))),
            "{plan:?}"
        );
    }

    /// At least two seeks of the requests go through the session index and no step walks the table, on a ledger whose
    /// statistics make the key index look selective: the named sessions are a chunk of the page's rows, and each costs
    /// the first rows of its own session.
    #[test]
    fn the_session_identities_read_seeks_the_session_index_for_each_named_session() {
        let sessions = vec![
            SessionSpendKey {
                key_id: "k".to_string(),
                key_generation: 0,
                session_id: "s1".to_string(),
            },
            SessionSpendKey {
                key_id: "k".to_string(),
                key_generation: 0,
                session_id: "s2".to_string(),
            },
        ];
        let seeks_the_session_index = |plan: &[String]| {
            assert!(
                plan.iter()
                    .filter(|step| step.starts_with("SEARCH r ")
                        && step.contains(" USING INDEX requests_session "))
                    .count()
                    >= 2,
                "{plan:?}"
            );
            assert!(
                !plan
                    .iter()
                    .any(|step| step.starts_with("SCAN r") || step.contains("SCAN requests")),
                "a named session never walks the table: {plan:?}"
            );
        };
        let (sql, binds) = session_identities_statement(&sessions);
        seeks_the_session_index(&plan_under(
            &sql,
            binds,
            &[
                ("requests", "requests_key", "1000 1 1"),
                ("requests", "requests_session", "1000 1000 1"),
            ],
        ));
    }

    /// The session burn chart's two reads bound the request by its own `received_at` beside the attempt's start,
    /// which no index leads with, so the request side seeks the range under each scope the reads bind, rather than
    /// walking every retained session.
    #[test]
    fn the_session_burn_reads_search_the_requests_by_their_received_range() {
        // The requests' range is the outer loop and each of its requests looks its attempts up by id: an attempts index
        // leading the join would walk the whole request range once per attempt it found.
        let ranged = |plan: &[String]| {
            let mut loops = plan
                .iter()
                .filter(|step| step.starts_with("SEARCH") || step.starts_with("SCAN"));
            loops.next().is_some_and(|step| {
                step.starts_with("SEARCH r USING INDEX ")
                    && step.contains("received_at>?")
                    && step.contains("received_at<?")
            }) && loops.next().is_some_and(|step| {
                step.starts_with("SEARCH a USING ") && step.contains("request_id=?")
            }) && !plan.iter().any(|step| step.starts_with("SCAN"))
        };
        let keys = [
            KeySelector {
                key_id: "k".into(),
                key_generation: Some(1),
            },
            KeySelector {
                key_id: UNATTRIBUTED.into(),
                key_generation: None,
            },
        ];
        let pools = ["p".to_string()];
        let accounts = ["a".to_string(), "b".to_string()];
        let scopes: [(&[String], &[KeySelector], &[String]); 4] = [
            (&[], &[], &[]),
            (&accounts, &[], &[]),
            (&[], &keys, &[]),
            (&[], &[], &pools),
        ];
        for (accounts, keys, pools) in scopes {
            let (sql, binds) = top_sessions_statement(0, 3_600_000, 20, accounts, keys, pools);
            let top = plan_of(&sql, binds);
            assert!(
                ranged(&top) && top[0].starts_with("SEARCH r USING INDEX requests_received "),
                "{accounts:?} {keys:?} {pools:?}: {top:?}"
            );
            let (sql, binds) = session_attempts_statement(
                0,
                3_600_000,
                &["s1".to_string(), "s2".to_string()],
                keys,
                pools,
            );
            let attempts = plan_of(&sql, binds);
            assert!(ranged(&attempts), "{keys:?} {pools:?}: {attempts:?}");
        }
    }

    /// The fill's sum seeks the session index once per named session and walks no table, as the identities read does.
    #[test]
    fn the_session_spend_first_fill_seeks_the_session_index_for_each_named_session() {
        let sessions = vec![
            SessionSpendKey {
                key_id: "k".to_string(),
                key_generation: 0,
                session_id: "s1".to_string(),
            },
            SessionSpendKey {
                key_id: "k".to_string(),
                key_generation: 0,
                session_id: "s2".to_string(),
            },
        ];
        let (sql, binds) = session_spend_of_statement(&sessions);
        let plan = plan_under(
            &sql,
            binds,
            &[
                ("requests", "requests_key", "1000 1 1"),
                ("requests", "requests_session", "1000 1000 1"),
            ],
        );
        assert!(
            seeks_without_a_scan(
                &plan,
                "requests",
                &["r"],
                "requests_session",
                &["session_id=?"]
            ),
            "{plan:?}"
        );
    }

    /// The plan of each statement the sessions route reads its listed sessions' stored totals through, on statistics
    /// that make the table look small, as an empty file's do.
    fn totals_plan(sql: &str, binds: Vec<rusqlite::types::Value>, table: &str) -> Vec<String> {
        plan_under(
            sql,
            binds,
            &[
                (table, &format!("sqlite_autoindex_{table}_1"), "1 1 1 1 1"),
                ("session_sums", "session_sums_received_hour", "1 1"),
            ],
        )
    }

    /// Each read of a listed session's stored totals seeks its table's key once per named session and walks neither
    /// table, so a poll costs a seek per session whatever the tables hold.
    #[test]
    fn the_session_totals_reads_seek_each_tables_key_once_per_named_session() {
        let sessions = vec![
            SessionSpendKey {
                key_id: "k".to_string(),
                key_generation: 0,
                session_id: "s1".to_string(),
            },
            SessionSpendKey {
                key_id: "k".to_string(),
                key_generation: 0,
                session_id: "s2".to_string(),
            },
        ];
        let seek = ["key_id=?", "key_generation=?", "session_id=?"];
        for (table, (sql, binds)) in [
            ("session_sums", session_sums_statement(&sessions)),
            ("session_facts", session_facts_statement(&sessions)),
        ] {
            let plan = totals_plan(&sql, binds, table);
            assert!(
                seeks_without_a_scan(&plan, table, &["s"], "PRIMARY KEY", &seek),
                "{table}: {plan:?}"
            );
        }
    }

    /// The totals' read answers a request once with its highest-index attempt, the one that served it: each request's
    /// retry starts, and so completes, before its first attempt, so a pick of the latest start or completion takes the
    /// wrong one, and each attempt sits on its own account, so an answer names the attempt it took.
    #[test]
    fn the_session_totals_read_takes_the_highest_attempt() {
        let (db, _dir) = crate::db::open_temp();
        let request = |id: &str| RequestRecord {
            id: id.into(),
            received_at: 1_000,
            key_id: Some("k".into()),
            session_id: Some("s".into()),
            canonical_model: "claude-sonnet-5".into(),
            kind: "inference".into(),
            ..Default::default()
        };
        let attempt = |id: &str, attempt: u32, account: &str, started_at: i64| AttemptRecord {
            request_id: id.into(),
            attempt,
            account_id: account.into(),
            started_at,
            ..Default::default()
        };
        db.insert_request(
            &request("r1"),
            &[attempt("r1", 1, "a", 100), attempt("r1", 2, "b", 50)],
            None,
        )
        .unwrap();
        db.insert_request(
            &request("r2"),
            &[attempt("r2", 1, "c", 200), attempt("r2", 2, "d", 150)],
            None,
        )
        .unwrap();
        let sessions = [SessionSpendKey {
            key_id: "k".to_string(),
            key_generation: 0,
            session_id: "s".to_string(),
        }];
        let (sql, binds) = session_spend_of_statement(&sessions);
        let served: Vec<Option<String>> = db
            .read_blocking(|c| session_requests_of(c, &sql, binds))
            .unwrap()
            .into_iter()
            .map(|request| request.serving.map(|s| s.account_id))
            .collect();
        assert_eq!(served, [Some("b".to_string()), Some("d".to_string())]);
    }

    /// A session's totals read a refused request for the session's newest instants and its agent's first request, so
    /// the totals' read answers it with its flag. A request with no key or no session has no row to land on, and the
    /// read's key join leaves it out.
    #[test]
    fn the_session_totals_read_answers_a_refused_request_with_its_flag_and_leaves_keyless_and_sessionless_ones_out(
    ) {
        let (db, _dir) = crate::db::open_temp();
        let request =
            |id: &str, received_at: i64, key: Option<&str>, session: Option<&str>| RequestRecord {
                id: id.into(),
                received_at,
                key_id: key.map(String::from),
                session_id: session.map(String::from),
                canonical_model: "claude-sonnet-5".into(),
                kind: "inference".into(),
                ..Default::default()
            };
        let attempt = |id: &str| AttemptRecord {
            request_id: id.into(),
            attempt: 1,
            account_id: "a".into(),
            started_at: 100,
            ..Default::default()
        };
        db.insert_request(
            &request("served", 1_000, Some("k"), Some("s")),
            &[attempt("served")],
            None,
        )
        .unwrap();
        db.insert_request(
            &RequestRecord {
                refused: true,
                ..request("refused", 2_000, Some("k"), Some("s"))
            },
            &[],
            None,
        )
        .unwrap();
        db.insert_request(
            &request("keyless", 3_000, None, Some("s")),
            &[attempt("keyless")],
            None,
        )
        .unwrap();
        db.insert_request(
            &request("sessionless", 4_000, Some("k"), None),
            &[attempt("sessionless")],
            None,
        )
        .unwrap();
        let sessions = [SessionSpendKey {
            key_id: "k".to_string(),
            key_generation: 0,
            session_id: "s".to_string(),
        }];
        let (sql, binds) = session_spend_of_statement(&sessions);
        let receipts: Vec<(i64, bool)> = db
            .read_blocking(|c| session_requests_of(c, &sql, binds))
            .unwrap()
            .into_iter()
            .map(|request| (request.received_at, request.refused))
            .collect();
        assert_eq!(receipts, [(1_000, false), (2_000, true)]);
    }

    /// A historical session row counts its own holder's placements alone: main's pin events from the row's key
    /// generation on, and before the generation a live key now holds the id under, so an earlier holder's pin and the
    /// live holder's both stay out.
    #[test]
    fn a_historical_sessions_placements_count_main_s_pins_from_its_generation_to_the_live_one() {
        let (db, _dir) = crate::db::open_temp();
        for at in [9_999, 10_001, 20_001] {
            db.insert_event(&EventRecord {
                at,
                kind: PIN_CREATED.into(),
                key_id: Some("k".into()),
                session_id: Some("s".into()),
                agent_id: Some(MAIN_AGENT.into()),
                ..Default::default()
            })
            .unwrap();
        }
        let session = SessionSpendKey {
            key_id: "k".to_string(),
            key_generation: 10_000,
            session_id: "s".to_string(),
        };
        let live = LiveKeys(BTreeMap::from([("k".to_string(), 20_000)]));
        assert_eq!(
            db.read_blocking(|c| session_placements(c, std::slice::from_ref(&session), &live))
                .unwrap(),
            BTreeMap::from([(session.clone(), 1)]),
            "the pin at 10_001 alone, between the row's generation and the live one"
        );
    }

    #[test]
    fn the_newest_events_of_a_kind_are_read_by_seeking_to_the_kind() {
        let plan = plan_of(
            RECENT_EVENTS_OF_KIND,
            vec![
                rusqlite::types::Value::Text("model_rejected".into()),
                rusqlite::types::Value::Integer(50),
            ],
        );
        assert!(
            plan.iter()
                .any(|step| step.starts_with("SEARCH events USING")
                    && step.contains("events_kind_at")),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN")),
            "a poll never walks the whole history: {plan:?}"
        );
    }

    /// Each named account's arm and the moves' arm seek an index of their own within the range in the page's order, so
    /// none sorts its rows ahead of the merge, on an empty ledger and on statistics shaped like a live file's, where
    /// the table holds thousands of events, an account hundreds and a kind fewer. Each account's arm stops at a page.
    /// The moves' arm reads the range's moves until it holds a page, so it reads each move of the range where the named
    /// accounts left few. It names its kind for its seek, since no index leads with `from_account_id`, and an arm that
    /// read two accounts would sort their rows.
    #[test]
    fn the_event_page_under_an_account_filter_seeks_each_arm_and_scans_no_range() {
        let arms_seek_in_order = |accounts: &[&str]| {
            let filter = RoutingLogFilter {
                from: 0,
                to: 3_600_000,
                accounts: accounts.iter().map(|a| a.to_string()).collect(),
                ..RoutingLogFilter::default()
            };
            let statement = event_statement(&filter).expect("no kind is named, so events are read");
            let (sql, binds) = event_rows_statement(statement, Direction::Desc, None, 51);
            let reads = [
                ("an empty ledger", plan_of(&sql, binds.clone())),
                (
                    "a live file's statistics",
                    plan_under(
                        &sql,
                        binds,
                        &[
                            ("events", "events_account", "12000 500 2"),
                            ("events", "events_at", "12000 2"),
                            ("events", "events_kind_at", "12000 150 1"),
                        ],
                    ),
                ),
            ];
            for (read, plan) in reads {
                let seeks_on = |index: &str, column: &str| {
                    plan.iter()
                        .filter(|step| {
                            step.starts_with(&format!("SEARCH e USING INDEX {index} ({column}=? "))
                                && step.contains("at>?")
                                && step.contains("at<?")
                        })
                        .count()
                };
                assert_eq!(
                    seeks_on("events_account", "account_id"),
                    accounts.len(),
                    "{read}: one seek per named account: {plan:?}"
                );
                assert_eq!(
                    seeks_on("events_kind_at", "kind"),
                    1,
                    "{read}: one seek for the moves: {plan:?}"
                );
                assert_eq!(
                    plan.iter()
                        .filter(|step| step.starts_with("SEARCH e "))
                        .count(),
                    accounts.len() + 1,
                    "{read}: no other read of the events: {plan:?}"
                );
                for (place, step) in plan
                    .iter()
                    .enumerate()
                    .filter(|(_, step)| step.starts_with("SEARCH e "))
                {
                    let arm = plan[..place]
                        .last()
                        .and_then(|before| before.strip_prefix("CO-ROUTINE "))
                        .unwrap_or_else(|| {
                            panic!("{read}: {step} reads no arm of its own: {plan:?}")
                        });
                    assert_eq!(
                        plan.get(place + 1),
                        Some(&format!("SCAN {arm}")),
                        "{read}: a sort stands between {step} and the merge: {plan:?}"
                    );
                }
                assert!(
                    !plan.iter().any(|step| step.starts_with("SCAN e")),
                    "{read}: {plan:?}"
                );
                assert!(
                    !plan.iter().any(|step| step.contains("events_at")),
                    "{read}: {plan:?}"
                );
            }
        };
        arms_seek_in_order(&["a"]);
        arms_seek_in_order(&["a", "b"]);
    }

    /// The plans of a dry run's sample page for `subject`, on the first page and on a page past its cursor.
    fn sample_page_plans(base: &str, subject: &str) -> [Vec<String>; 2] {
        use rusqlite::types::Value;
        let first = plan_of(
            &format!("{base}{GUARDRAIL_SAMPLE_ORDER_SQL}3"),
            vec![
                Value::from(subject.to_string()),
                Value::from(0_i64),
                Value::from(50_i64),
            ],
        );
        let later = plan_of(
            &format!("{base}{GUARDRAIL_SAMPLE_CURSOR_SQL}{GUARDRAIL_SAMPLE_ORDER_SQL}5"),
            vec![
                Value::from(subject.to_string()),
                Value::from(0_i64),
                Value::from(3_600_000_i64),
                Value::from("r1".to_string()),
                Value::from(50_i64),
            ],
        );
        [first, later]
    }

    /// Whether the plan's first seek goes through `index` and no step walks a whole table.
    fn seeks_through(plan: &[String], index: &str) -> bool {
        plan.iter()
            .find(|step| step.starts_with("SEARCH"))
            .is_some_and(|step| step.starts_with(&format!("SEARCH r USING INDEX {index} ")))
            && !plan.iter().any(|step| step.starts_with("SCAN"))
    }

    /// No index leads with `pool_id`, so a pool's page ranges over the received times from the window's start and
    /// checks the pool row by row, and a rewritten predicate that lost the range would walk every request.
    #[test]
    fn the_pool_sample_page_walks_requests_received() {
        for plan in sample_page_plans(GUARDRAIL_SAMPLE_POOL_SQL, "main") {
            assert!(seeks_through(&plan, "requests_received"), "{plan:?}");
        }
    }

    #[test]
    fn the_key_sample_page_seeks_requests_key() {
        for plan in sample_page_plans(GUARDRAIL_SAMPLE_KEY_SQL, "k1") {
            assert!(seeks_through(&plan, "requests_key"), "{plan:?}");
        }
    }

    /// Whether the plan seeks `table` through `index` on every column of `seek`, and no step walks `table` under its
    /// own name or under any of `aliases`. A `SCAN` step names the alias where the statement has one, and a correlated
    /// seek on an inner reference satisfies the seek half on its own, so both halves are checked against the
    /// statement's aliases and the columns the seek must bind.
    fn seeks_without_a_scan(
        plan: &[String],
        table: &str,
        aliases: &[&str],
        index: &str,
        seek: &[&str],
    ) -> bool {
        let walks = |name: &str| {
            plan.iter().any(|step| {
                *step == format!("SCAN {name}") || step.starts_with(&format!("SCAN {name} "))
            })
        };
        plan.iter().any(|step| {
            step.starts_with("SEARCH ")
                && step.contains(index)
                && seek.iter().all(|column| step.contains(column))
        }) && !walks(table)
            && !aliases.iter().any(|alias| walks(alias))
    }

    /// The seek's terms as `EXPLAIN QUERY PLAN` prints them: the account and the bucket's range.
    const EXTRA_USAGE_SEEK: &[&str] = &["account_id=?", "bucket>?"];

    // Negative controls: each walks its table under its alias with a correlated seek per row, which the helper must
    // reject before its verdict on a rewrite counts.
    const LATEST_EXTRA_USAGE_WALK: &str =
        "SELECT account_id, bucket, is_enabled, in_use, monthly_limit, used_credits, utilization, currency, \
         disabled_reason, overage_reset, source, spend_limit_minor, spend_used_minor, spend_percent, spend_currency, \
         spend_exponent FROM extra_usage_samples e WHERE bucket >= ?1 AND rowid = (SELECT rowid FROM \
         extra_usage_samples WHERE account_id = e.account_id AND bucket >= ?1 ORDER BY bucket DESC, source = 'head' \
         DESC LIMIT 1) ORDER BY account_id";
    const LATEST_EXTRA_USAGE_POLLED_WALK: &str =
        "SELECT account_id, bucket, is_enabled, in_use, monthly_limit, used_credits, utilization, currency, \
         disabled_reason, overage_reset, source, spend_limit_minor, spend_used_minor, spend_percent, spend_currency, \
         spend_exponent FROM extra_usage_samples e WHERE bucket >= ?1 AND source = 'poll' AND rowid = (SELECT rowid \
         FROM extra_usage_samples WHERE account_id = e.account_id AND bucket >= ?1 AND source = 'poll' ORDER BY bucket \
         DESC LIMIT 1) ORDER BY account_id";
    const LATEST_EXTRA_USAGE_SHARE_WALK: &str =
        "SELECT account_id, bucket, is_enabled, in_use, monthly_limit, used_credits, utilization, currency, \
         disabled_reason, overage_reset, source, spend_limit_minor, spend_used_minor, spend_percent, spend_currency, \
         spend_exponent FROM extra_usage_samples e WHERE bucket >= ?1 AND utilization IS NOT NULL AND rowid = (SELECT \
         rowid FROM extra_usage_samples WHERE account_id = e.account_id AND bucket >= ?1 AND utilization IS NOT NULL \
         ORDER BY bucket DESC, source = 'head' DESC LIMIT 1) ORDER BY account_id";

    #[test]
    fn the_latest_extra_usage_reads_seek_each_accounts_newest_row() {
        const PRIMARY_KEY: &str = "sqlite_autoindex_extra_usage_samples_1";
        for before in [
            LATEST_EXTRA_USAGE_WALK,
            LATEST_EXTRA_USAGE_POLLED_WALK,
            LATEST_EXTRA_USAGE_SHARE_WALK,
        ] {
            let plan = plan_of(before, vec![rusqlite::types::Value::from(0_i64)]);
            assert!(
                !seeks_without_a_scan(
                    &plan,
                    "extra_usage_samples",
                    &["e"],
                    PRIMARY_KEY,
                    EXTRA_USAGE_SEEK
                ),
                "the helper rejects the walk under its alias: {before}: {plan:?}"
            );
        }
        for sql in [
            LATEST_EXTRA_USAGE_SQL,
            LATEST_EXTRA_USAGE_POLLED_SQL,
            LATEST_EXTRA_USAGE_SHARE_SQL,
        ] {
            let plan = plan_of(sql, vec![rusqlite::types::Value::from(0_i64)]);
            assert!(
                seeks_without_a_scan(
                    &plan,
                    "extra_usage_samples",
                    &["e", "s"],
                    PRIMARY_KEY,
                    EXTRA_USAGE_SEEK
                ),
                "{sql}: {plan:?}"
            );
        }
    }

    /// 2026-01-15 00:00 UTC in seconds, inside the test cost model's effective range.
    const HOUR: i64 = 1_768_435_200;
    const TIER: &str = "default_claude_max_20x";

    /// A plan row's figure over its whole usage is the one `price_row` answered on its counts, so the group's sums
    /// price only its cache halves again.
    #[test]
    fn a_plan_rows_whole_equivalent_comes_from_its_priced_row_and_is_not_priced_again() {
        let tables = crate::test_tables::subscription_costs();
        let model = "claude-sonnet-5-5";
        let mut row = RollupRow::key(
            HOUR,
            "k",
            0,
            "p",
            "a",
            model,
            "inference",
            "-",
            "-",
            "-",
            "-",
            "standard",
            "plan",
            "standard",
            "-",
            "-",
        );
        row.requests = 1;
        row.input_tokens = 1_000;
        row.cache_read_tokens = 500;
        row.output_tokens = 100;
        let at = HOUR * 1_000;
        let entrypoint = entrypoint_of_client(&row.client);
        // A figure no pricing of the row's usage answers, so a sum that priced it again reads another one.
        let mut sums = EquivalentSums::default();
        sums.add_priced(&row, row.usage(), true, Some(0.0625), |priced| {
            tables.equivalent_at(SEVEN_DAY, entrypoint, model, priced, at, at, at)
        });
        assert_eq!(
            sums.cost.figure(),
            Some(0.0625),
            "the whole usage is not priced again"
        );
    }

    /// No reader of a priced row reads its shares, since the shares a route answers come from the share fold, so
    /// `priced` prices no share window of a plan row whose account tier the cost model sizes, while the same row at its
    /// own key prices them.
    #[test]
    fn priced_prices_no_share_window_of_a_plan_row_on_a_sized_tier() {
        let prices = crate::test_tables::api_prices();
        let costs = crate::test_tables::subscription_costs();
        let mut row = RollupRow::key(
            HOUR,
            "k",
            0,
            "p",
            "a",
            "claude-opus-5-5",
            "inference",
            "-",
            "-",
            "-",
            "-",
            "standard",
            "plan",
            "standard",
            TIER,
            "-",
        );
        row.requests = 1;
        row.input_tokens = 1_000;
        row.output_tokens = 100;
        let own_key = price_row(
            &prices,
            &costs,
            &row.price_key(last_millisecond(row.hour), HOUR * 1_000),
            row.usage(),
        );
        assert!(
            own_key.shares.is_some(),
            "the tier is sized, so the row's own key prices its windows: {own_key:?}"
        );
        let part = Part::whole(&row);
        let read = priced(&row, part, &prices, &costs, HOUR * 1_000);
        assert_eq!(read.shares, None, "{read:?}");
        assert_eq!(
            (&read.usd, &read.equivalent),
            (&own_key.usd, &own_key.equivalent),
            "the dollars and the equivalent stand"
        );
    }

    /// The plan sums fold the figure the row's priced figures carry, so a figure no pricing of the row's usage answers
    /// reads back from the group's sums. A fold that priced the usage again would read the same figure the priced row
    /// holds in production, which leaves only this sentinel to tell the two apart.
    #[test]
    fn the_plan_sums_fold_the_priced_rows_equivalent_and_never_price_its_usage_again() {
        let costs = crate::test_tables::subscription_costs();
        let model = "claude-sonnet-5-5";
        let mut row = RollupRow::key(
            HOUR,
            "k",
            0,
            "p",
            "a",
            model,
            "inference",
            "-",
            "-",
            "-",
            "-",
            "standard",
            "plan",
            "standard",
            "-",
            "-",
        );
        row.requests = 1;
        row.input_tokens = 1_000;
        row.output_tokens = 100;
        let sentinel = 0.375;
        let at = HOUR * 1_000;
        let repriced = costs.equivalent_at(
            SEVEN_DAY,
            entrypoint_of_client(&row.client),
            model,
            row.usage(),
            at,
            at,
            at,
        );
        assert_ne!(
            repriced,
            Some(sentinel),
            "the sentinel is a figure the pricer does not answer for this usage"
        );
        let mut plan = PlanSums::default();
        plan.add(
            &row,
            Part::whole(&row),
            &row.price_key(last_millisecond(row.hour), at),
            Priced {
                equivalent: Some(sentinel),
                ..Priced::default()
            },
            &costs,
            true,
        );
        assert_eq!(
            plan.equivalent.cost.figure(),
            Some(sentinel),
            "the sums read the priced row's figure"
        );
    }

    /// The hour of a date's midnight, in seconds.
    fn hour_at(date: &str) -> i64 {
        effective_instant(date).expect("a date") / 1_000
    }

    /// The price fixture's two entries take effect on 2026-01-01 and 2026-02-01, so a range across February splits
    /// there and nowhere else: before the first entry `in_force` already reads the first, so its date is no edge. A
    /// span prices at the last millisecond of its first hour, and one that starts before the earliest entry at that
    /// entry's instant.
    #[test]
    fn revision_spans_split_a_range_where_the_price_revision_in_force_changes() {
        let prices = crate::test_tables::api_prices();
        let (from, january, february, to) = (
            hour_at("2025-12-15"),
            hour_at("2026-01-01"),
            hour_at("2026-02-01"),
            hour_at("2026-03-01"),
        );
        assert_eq!(
            revision_spans(&prices, from, to),
            [
                Span {
                    from_hour: from,
                    to_hour: february,
                    at: january * 1_000
                },
                Span {
                    from_hour: february,
                    to_hour: to,
                    at: february * 1_000 + 3_599_999
                },
            ],
            "two spans meeting at the second entry's hour"
        );
        let (inside_from, inside_to) = (hour_at("2026-02-02"), hour_at("2026-02-20"));
        assert_eq!(
            revision_spans(&prices, inside_from, inside_to),
            [Span {
                from_hour: inside_from,
                to_hour: inside_to,
                at: inside_from * 1_000 + 3_599_999
            }],
            "one span when no revision starts inside the range"
        );
    }

    /// A lifetime read passes `i64::MIN`: the first span keeps the sentinel as its SQL bound, so `hour >= ?` still
    /// clears every row, and prices at the price list's earliest instant, so nothing multiplies the sentinel.
    #[test]
    fn a_lifetime_span_keeps_the_sentinel_bound_and_prices_at_the_earliest_entry() {
        let prices = crate::test_tables::api_prices();
        let to = hour_at("2026-03-01");
        let spans = revision_spans(&prices, i64::MIN, to);
        assert_eq!(
            (spans[0].from_hour, spans[0].at),
            (i64::MIN, hour_at("2026-01-01") * 1_000)
        );
        assert_eq!(spans.last().map(|span| span.to_hour), Some(to));
    }

    /// A group of rows on a model the revision lacks prices at nothing, and its dollars start from a positive zero: a
    /// signed zero on the wire is read back as -$0.00.
    #[test]
    fn a_group_of_unpriced_rows_answers_an_unsigned_zero() {
        let mut row = RollupRow::key(
            HOUR,
            "k",
            0,
            "p",
            "a",
            "gpt-5",
            "inference",
            "-",
            "-",
            "-",
            "-",
            "standard",
            "plan",
            "standard",
            "-",
            "-",
        );
        row.requests = 1;
        row.input_tokens = 10;
        let groups = breakdown(
            &[row],
            GroupBy::All,
            false,
            &LiveKeys::default(),
            &[],
            &crate::test_tables::api_prices(),
            &crate::test_tables::subscription_costs(),
            HOUR * 1_000,
        );
        assert_eq!(serde_json::to_string(&groups[0].cost_usd).unwrap(), "0.0");
    }

    /// Request rows whose counts stand above the stored row's are no split of it: a row of 100 input tokens with a side
    /// of 150 prices its 100 whole at its hour's end, where a subtraction with a floor at zero would price 150 at the
    /// side's instant and tokens the rollups do not hold.
    #[test]
    fn a_row_whose_sides_hold_more_than_its_own_counts_prices_whole_at_its_hours_end() {
        let mut row = RollupRow::key(
            HOUR,
            "k",
            0,
            "p",
            "a",
            "claude-opus-5-5",
            "inference",
            "-",
            "-",
            "-",
            "-",
            "standard",
            "billed",
            "standard",
            "-",
            "-",
        );
        row.requests = 1;
        row.input_tokens = 100;
        let side = Side {
            at: HOUR * 1_000 + 1_800_000,
            counts: BTreeMap::from([(
                SideKey::of(&row),
                SideCounts {
                    usage: PinUsage {
                        input: 150,
                        ..PinUsage::default()
                    },
                    thinking: 0,
                    searches: 0,
                },
            )]),
        };
        let sides = Sides(BTreeMap::from([(HOUR, vec![side])]));
        assert_eq!(
            row_parts(&row, &sides)
                .map(|part| (part.at, part.counts.usage))
                .collect::<Vec<_>>(),
            [(
                HOUR * 1_000 + 3_599_999,
                PinUsage {
                    input: 100,
                    ..PinUsage::default()
                },
            )]
        );
    }

    /// An answer that reported no speed was served standard whatever the request asked for, so its row files and
    /// prices at the standard cells, as the session burn prices the same attempt.
    #[test]
    fn an_answer_that_reported_no_speed_folds_and_prices_at_the_standard_cells_on_a_fast_request() {
        use crate::rollup::{fold_request, read_rollups, PLAN_FUNDING, STANDARD_SPEED};
        const OPUS: &str = "claude-opus-5-5";
        let prices = crate::test_tables::api_prices();
        let (db, _dir) = crate::db::open_temp();
        let r = RequestRecord {
            received_at: 3_700_000,
            canonical_model: OPUS.into(),
            requested_speed: Some("fast".into()),
            ..Default::default()
        };
        let answered = AttemptRecord {
            account_kind: AccountKind::Oauth,
            input_tokens: Some(1_000_000),
            speed: None,
            ..Default::default()
        };
        db.write(|c| {
            let tx = c.transaction()?;
            fold_request(&tx, &r, std::slice::from_ref(&answered), &prices)?;
            tx.commit()?;
            Ok(())
        })
        .unwrap();
        let rows = db
            .read_blocking(|c| read_rollups(c, 0, i64::MAX, &RollupSelect::default()))
            .unwrap();
        assert_eq!(
            rows.iter()
                .map(|row| (row.speed.as_str(), row.funding.as_str(), row.input_tokens))
                .collect::<Vec<_>>(),
            [(STANDARD_SPEED, PLAN_FUNDING, 1_000_000)],
            "the answer's own speed keys the row"
        );
        let row = &rows[0];
        let costs = crate::test_tables::subscription_costs();
        let part = Part::whole(row);
        let usd = priced(row, part, &prices, &costs, row.hour * 1_000)
            .usd
            .expect("the test list carries the model")
            .total();
        let standard = prices.in_force(r.received_at).models[OPUS].standard.input;
        let counts = PinUsage {
            input: 1_000_000,
            cache_read: 0,
            write_5m: 0,
            write_1h: 0,
            output: 0,
        };
        let table = prices.in_force(r.received_at);
        let attempt_usd = table
            .estimate_banded(
                OPUS,
                Speed::of(answered.speed.as_deref()),
                table.band_of(OPUS, counts.prompt_tokens()),
                counts,
            )
            .expect("the test list carries the model")
            .total();
        assert!(
            (usd - standard).abs() < 1e-9 && (usd - attempt_usd).abs() < 1e-9,
            "{usd} against the standard input cell {standard} and the attempt's own price {attempt_usd}"
        );
    }

    /// A fast retry beside a standard answer folds into two deltas, each at its own speed and funding, so each
    /// prices at its own cells once the row carries no dollar: a million input tokens at the fast cell and a million
    /// at the standard one.
    #[test]
    fn a_fast_attempt_beside_a_standard_one_folds_into_two_deltas_priced_at_their_own_cells() {
        use crate::rollup::{FAST_FUNDING, PLAN_FUNDING, STANDARD_BAND, STANDARD_SPEED};
        const OPUS: &str = "claude-opus-5-5";
        let prices = crate::test_tables::api_prices();
        let r = RequestRecord {
            received_at: 3_700_000,
            canonical_model: OPUS.into(),
            ..Default::default()
        };
        let million = |speed: &str| AttemptRecord {
            account_kind: AccountKind::Oauth,
            input_tokens: Some(1_000_000),
            speed: Some(speed.into()),
            ..Default::default()
        };
        let deltas = deltas_of(&r, &[million("fast"), million(STANDARD_SPEED)], &prices);
        let seen: Vec<_> = deltas
            .iter()
            .map(|d| {
                (
                    (d.band.as_str(), d.speed.as_str(), d.funding.as_str()),
                    (d.input_tokens, d.attempts, d.requests),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                ((STANDARD_BAND, "fast", FAST_FUNDING), (1_000_000, 1, 0)),
                (
                    (STANDARD_BAND, STANDARD_SPEED, PLAN_FUNDING),
                    (1_000_000, 1, 1)
                ),
            ]
        );
        let costs = crate::test_tables::subscription_costs();
        let priced: f64 = deltas
            .iter()
            .map(|d| {
                let part = Part::whole(d);
                priced(d, part, &prices, &costs, d.hour * 1_000)
                    .usd
                    .expect("the test list carries the model")
                    .total()
            })
            .sum();
        let row = &prices.in_force(r.received_at).models[OPUS];
        let fast = row
            .fast
            .as_ref()
            .expect("the test list's Opus 5.5 serves fast");
        assert!(
            (priced - (fast.input + row.standard.input)).abs() < 1e-9,
            "{priced} against the fast and the standard input cells over a million each"
        );
    }

    /// The fold files an answered attempt under the speed its answer reported, so no row it folds today holds tokens
    /// under the fast speed with plan funding. A ledger can still hold such rows from a fold before that rule, since
    /// rollups stay for 365 days by default. The burn prices such a row on the plan it drew from, its window shares and
    /// figures as a standard row of the same usage reads them, while its list dollars read the cells of the speed the
    /// row is filed under, as the breakdown's cost does.
    #[tokio::test]
    async fn a_row_filed_under_the_asked_fast_speed_with_plan_funding_prices_as_a_standard_row() {
        use crate::rollup::{fold_delta, PLAN_FUNDING};
        const MAX_20X: &str = "default_claude_max_20x";
        const NOW: i64 = 1_798_761_600_000;
        let tables = PlanTables::shipped();
        let prices = PriceRevisions::shipped();
        let filter = SeriesFilter {
            from: 0,
            to: 7_200_000,
            bucket_seconds: 3_600,
            accounts: vec!["a".into()],
            ..SeriesFilter::default()
        };
        let point = async |speed: &str| {
            let row = RollupRow {
                input_tokens: 1_000,
                output_tokens: 100,
                ..RollupRow::key(
                    3_600,
                    "k",
                    0,
                    "p",
                    "a",
                    "claude-opus-5-5",
                    "inference",
                    UNATTRIBUTED,
                    UNATTRIBUTED,
                    "none",
                    NO_CLASS,
                    speed,
                    PLAN_FUNDING,
                    "standard",
                    MAX_20X,
                    "-",
                )
            };
            let (db, _dir) = crate::db::open_temp();
            let db = Arc::new(db);
            db.write(|c| {
                let tx = c.transaction()?;
                fold_delta(&tx, &row)?;
                tx.commit()?;
                Ok(())
            })
            .unwrap();
            let mut groups = burn_groups_paged(
                &db,
                &tables,
                &prices,
                &filter,
                GroupBy::All,
                &LiveKeys::default(),
                &[],
                NOW,
            )
            .await
            .unwrap();
            assert_eq!(groups.len(), 1, "one group of every row: {groups:?}");
            groups
                .remove(0)
                .2
                .into_iter()
                .find(|p| p.at == 3_600_000)
                .unwrap()
        };
        let standard = point("standard").await;
        assert!(
            standard.five_hour_share.is_some_and(|share| share > 0.0),
            "{standard:?}"
        );
        // The plan's list dollars read the cells the row files under, as the breakdown's dollars price a row, so they
        // are left out of the plan's shares and figures this case reads.
        assert_eq!(
            BurnPoint {
                plan_usd: standard.plan_usd,
                ..point("fast").await
            },
            standard,
            "an asked speed never prices as a served one"
        );
    }

    #[test]
    fn the_sql_folds_agree_with_the_rust_folds_on_every_branch() {
        use crate::rollup::{fold_effort, fold_identifier};
        let conn = Connection::open_in_memory().unwrap();
        let fold = |expr: &str, sample: Option<&str>| -> String {
            conn.query_row(&format!("SELECT {expr}"), params![sample], |r| r.get(0))
                .unwrap()
        };
        let effort = effort_fold_sql("?1");
        for sample in [
            None,
            Some("high"),
            Some("none"),
            Some("HIGH"),
            Some("ultra"),
        ] {
            assert_eq!(fold(&effort, sample), fold_effort(sample), "{sample:?}");
        }
        let class = class_fold_sql("?1");
        let (bound, past) = ("x".repeat(64), "x".repeat(65));
        for sample in [
            None,
            Some(""),
            Some("main"),
            Some("a/b:c.d_e-f"),
            Some("bad class"),
            Some(bound.as_str()),
            Some(past.as_str()),
            Some("caf\u{e9}"),
        ] {
            let rust = sample.map_or_else(|| NO_CLASS.to_string(), fold_identifier);
            assert_eq!(fold(&class, sample), rust, "{sample:?}");
        }
    }

    #[test]
    fn the_session_attempts_read_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let sessions = ["s007".to_string(), "s008".to_string()];
        // The key that holds nearly every row, which would draw the planner to its own index over its whole range.
        let main = [KeySelector {
            key_id: "main".into(),
            key_generation: Some(KEY_GENERATION),
        }];
        for keys in [&[][..], &main[..]] {
            let (sql, binds) = session_attempts_statement(FROM, TO, &sessions, keys, &[]);
            let steps = plan(&db, &sql, params_from_iter(binds));
            assert!(
                seeks(
                    &steps,
                    "requests_session",
                    &["session_id=?", "received_at>?", "received_at<?"]
                ) && seeks(&steps, "sqlite_autoindex_attempts_1", &["request_id=?"])
                    && !walks(&steps, &["attempts", "a", "requests", "r"]),
                "{keys:?}: {steps:?}"
            );
        }
    }

    #[test]
    fn the_newest_events_of_a_kind_read_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let steps = plan(&db, RECENT_EVENTS_OF_KIND, params!["pin_migrated", 50]);
        assert!(
            seeks(&steps, "events_kind_at", &["kind=?"]) && !walks(&steps, &["events"]),
            "{steps:?}"
        );
    }

    /// A dry run's sample page for `subject` under `base`, on the first page and on a page past its cursor, composed as
    /// `guardrail_sample_page` composes them.
    fn sample_pages(db: &LedgerDb, base: &str, subject: &str) -> [Vec<String>; 2] {
        [
            plan(
                db,
                &format!("{base}{GUARDRAIL_SAMPLE_ORDER_SQL}3"),
                params![subject, FROM, 51],
            ),
            plan(
                db,
                &format!("{base}{GUARDRAIL_SAMPLE_CURSOR_SQL}{GUARDRAIL_SAMPLE_ORDER_SQL}5"),
                params![subject, FROM, TO, "r1000", 51],
            ),
        ]
    }

    #[test]
    fn the_pool_sample_page_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        for steps in sample_pages(&db, GUARDRAIL_SAMPLE_POOL_SQL, "p1") {
            assert!(
                seeks(&steps, "requests_received", &["received_at>?"])
                    && !walks(&steps, &["requests", "r"]),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn the_key_sample_page_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        for steps in sample_pages(&db, GUARDRAIL_SAMPLE_KEY_SQL, "main") {
            assert!(
                seeks(&steps, "requests_key", &["key_id=?"]) && !walks(&steps, &["requests", "r"]),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn the_guardrail_counts_read_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        for steps in [
            plan(&db, GUARDRAIL_COUNTS_SQL, params![FROM, TO]),
            plan(&db, GUARDRAIL_BLOCKED_BYTES_SQL, params!["g1", FROM, TO]),
        ] {
            assert!(
                seeks(&steps, "request_guardrails_received", &["received_at>?"])
                    && !walks(&steps, &["request_guardrails", "g", "requests", "r"]),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn the_quota_sample_reads_keep_their_plans_under_statistics() {
        let (_dir, db) = seeded();
        let since = FROM / 1_000;
        for steps in [
            plan(&db, LATEST_QUOTA_SQL, params![since]),
            plan(
                &db,
                HOURLY_WINDOW_SAMPLES_SQL,
                params![since, TO / 1_000, since, TO / 1_000],
            ),
        ] {
            assert!(
                seeks(
                    &steps,
                    "quota_samples_account",
                    &["account_id=?", "window=?", "bucket>?"]
                ) && !walks(&steps, &["quota_samples", "q", "s"]),
                "{steps:?}"
            );
        }
    }

    #[test]
    fn the_request_list_by_key_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let filter = RequestFilter {
            keys: vec!["main".into()],
            ..RequestFilter::default()
        };
        let live = LiveKeys(BTreeMap::from([("main".into(), KEY_GENERATION)]));
        let (sql, args) = list_requests_statement(
            &filter,
            &live,
            RequestOrder::ReceivedAt,
            Direction::Desc,
            None,
            50,
        );
        let steps = plan(&db, &sql, params_from_iter(args));
        assert!(
            seeks(&steps, "requests_key", &["key_id=?"]) && !walks(&steps, &["requests"]),
            "{steps:?}"
        );
    }

    /// A poll over a range that holds the whole seeded ledger. The default order and one that ranks the ids in an inner
    /// select each spell the table on their own.
    #[test]
    fn a_poll_of_the_request_list_seeks_the_landing_stamps() {
        let (_dir, db) = seeded();
        let filter = RequestFilter {
            landed_after: Some(FROM),
            from: Some(FROM),
            to: Some(TO),
            ..RequestFilter::default()
        };
        for order in [RequestOrder::ReceivedAt, RequestOrder::DurationMs] {
            let (sql, args) = list_requests_statement(
                &filter,
                &LiveKeys::default(),
                order,
                Direction::Desc,
                None,
                50,
            );
            let steps = plan(&db, &sql, params_from_iter(args));
            assert!(
                seeks(&steps, "requests_landed_at", &["landed_at>?"]),
                "{order:?}: {steps:?}"
            );
        }
    }

    #[test]
    fn the_request_list_by_session_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let filter = RequestFilter {
            session: Some("s007".into()),
            ..RequestFilter::default()
        };
        let (sql, args) = list_requests_statement(
            &filter,
            &LiveKeys::default(),
            RequestOrder::ReceivedAt,
            Direction::Desc,
            None,
            50,
        );
        let steps = plan(&db, &sql, params_from_iter(args));
        assert!(
            seeks(&steps, "requests_session", &["session_id=?"]) && !walks(&steps, &["requests"]),
            "{steps:?}"
        );
    }

    /// The default page walks `requests_received` and sorts only the id that breaks a tie on the arrival (`USE TEMP
    /// B-TREE FOR LAST TERM OF ORDER BY`), where a null term ahead of the arrival would scan the table and sort every
    /// row the filters admit before the limit. Neither `seeks` nor `walks` reads this plan: its step is a `SCAN`
    /// through the index.
    #[test]
    fn the_unfiltered_request_list_walks_the_arrival_index_under_the_default_order() {
        let (_dir, db) = seeded();
        let (sql, args) = list_requests_statement(
            &RequestFilter::default(),
            &LiveKeys::default(),
            RequestOrder::ReceivedAt,
            Direction::Desc,
            None,
            50,
        );
        let steps = plan(&db, &sql, params_from_iter(args));
        assert!(
            steps
                .iter()
                .any(|step| step.contains("INDEX requests_received"))
                && !steps
                    .iter()
                    .any(|step| step == "USE TEMP B-TREE FOR ORDER BY"),
            "{steps:?}"
        );
    }

    /// Either index serves the session's decisions: the session's own, or the range's where the `LIKE` arm of the
    /// session filter's `OR` keeps the session index off.
    #[test]
    fn the_routing_log_by_session_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let filter = RoutingLogFilter {
            from: FROM,
            to: TO,
            session: Some("s007".into()),
            ..RoutingLogFilter::default()
        };
        let statement =
            decision_statement(&filter).expect("no kind is named, so decisions are read");
        let (sql, args) = decision_rows_statement(statement, Direction::Desc, None, 51);
        let steps = plan(&db, &sql, params_from_iter(args));
        assert!(
            (seeks(&steps, "decisions_at", &["at>?"])
                || seeks(&steps, "decisions_session", &["session_id=?"]))
                && !walks(
                    &steps,
                    &["attempts", "a", "x", "decisions", "d", "n", "requests", "r"]
                ),
            "{steps:?}"
        );
    }

    /// A pooled reader lent in autocommit holds one state from the body's first statement to its end, so a landing
    /// that commits between the body's two counts reaches neither, and the same reader counts it once the helper has
    /// returned.
    #[test]
    fn a_body_on_the_helper_reads_one_state_across_a_landing() {
        let (db, _dir) = crate::db::open_temp();
        let count = |c: &Connection| -> Result<i64, LedgerError> {
            Ok(c.query_row("SELECT COUNT(*) FROM requests", [], |r| r.get(0))?)
        };
        let counts = db
            .read_blocking(|c| {
                let (before, during) = on_one_snapshot(c, |c| {
                    let before = count(c)?;
                    db.insert_request(
                        &RequestRecord {
                            id: "r1".into(),
                            received_at: 1_000,
                            canonical_model: "claude-sonnet-5".into(),
                            kind: "inference".into(),
                            ..Default::default()
                        },
                        &[],
                        None,
                    )?;
                    Ok((before, count(c)?))
                })?;
                Ok((before, during, count(c)?))
            })
            .unwrap();
        assert_eq!(counts, (0, 0, 1));
    }
}
