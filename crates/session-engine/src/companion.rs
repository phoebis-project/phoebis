//! The companion's two reads, on the proxy listener under the API key. The allowance read answers the key's pool as the
//! router reads it, each active account under a pseudonym, and the asking session's pins. The session read answers the
//! session's display pin with its cache, its runways and the router's actions on it. Neither answer names a label, an
//! email, an account id or a key id, so a key holder learns what is left on the pool without learning whose accounts
//! serve it.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::extract::{RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use jiff::Timestamp;
use phoebis_ledger::{funding_of, Speed};
use phoebis_relay::is_valid_id as valid_id;
use phoebis_relay::{authenticated_key, new_request_id, no_store_routes};
use phoebis_routing::{
    longest_runway, warm, warm_until, AccountProjection, DisplayRow, FullState, HoldReason,
    Obstacle, PinActionKind, PinSlowDown, PinStanding, RegistrySnapshot, SessionStanding,
};
use phoebis_store::{
    AccountRow, AccountState, ApiKeyRow, BindClass, CompanionKey, PinBind, PoolRow,
    ProtectFableAllowance,
};
use serde::Serialize;

use crate::engine::{Engine, SessionRead};
use crate::routes::json;
use crate::sessions::state::{Action, ActionKind, MAIN_AGENT};
use crate::warming::plan::Stop;

const ALLOWANCE_PATH: &str = "/v0/companion/allowance";
const SESSION_PATH: &str = "/v0/companion/session";

/// The body's version, which the companion checks before it reads any other field.
const PROTOCOL: u32 = 1;

const MINUTE_MS: i64 = 60_000;

const READ_ATTEMPTS: u32 = 3;

struct CompanionState {
    engine: Arc<Engine>,
    companion_key: CompanionKey,
}

pub fn companion_router(engine: Arc<Engine>) -> Router {
    let companion_key = engine.parts.store.companion_key();
    no_store_routes(
        Router::new()
            .route(ALLOWANCE_PATH, get(allowance))
            .route(SESSION_PATH, get(session)),
    )
    .with_state(Arc::new(CompanionState {
        engine,
        companion_key,
    }))
}

#[derive(Serialize)]
struct Allowance {
    protocol: u32,
    now: String,
    pool: PoolView,
    accounts: Vec<AccountView>,
    pins: Vec<PinView>,
}

#[derive(Serialize)]
struct PoolView {
    pinning: &'static str,
    strategy: &'static str,
}

#[derive(Serialize)]
struct AccountView {
    id: String,
    funding: &'static str,
    tier: Option<String>,
    obstacle: Option<&'static str>,
    slow_down: Option<AccountSlowDownView>,
    /// The share of 7-day room that the account keeps for Fable, on a pool whose `protect_fable_allowance` is `steer`
    /// or `refuse`. Null on a pool at `off`, which keeps no room, and where the projection holds no figure: a paid
    /// source, an account with no Fable reading and under a cost model with no Fable week factor.
    fable_line: Option<f64>,
    windows: BTreeMap<String, WindowView>,
    spend: Vec<SpendView>,
}

#[derive(Serialize)]
struct AccountSlowDownView {
    factor: f64,
    speed: f64,
    since: Option<String>,
}

#[derive(Serialize)]
struct WindowView {
    utilization: f64,
    horizon_at: Option<String>,
    burn_per_hour: f64,
    demand_per_hour: f64,
    projected_at_horizon: f64,
    /// The line `runway_minutes` reads to, so a reader needs no rule for which of the pool's ceilings a window takes.
    ceiling: f64,
    /// The fit a fresh placement reads on the window, for a request that prices no rewrite, under the regime of the
    /// entrypoint on the session's most recently used pin, the base regime for a session with no pin, for a pin with no
    /// entrypoint and for an entrypoint that no regime lists: `fits`, `rewrite_only`, `least_bad`, `ending`,
    /// `fable_reserved` (`seven_day` at the Fable line, closed to the models other than Fable), `at_ceiling` (a weekly
    /// window at the pool's weekly ceiling) or `spent`.
    fit: &'static str,
    runway_minutes: Option<u64>,
}

#[derive(Serialize)]
struct SpendView {
    period: &'static str,
    spent_usd: f64,
    budget_usd: f64,
    period_end: String,
}

#[derive(Serialize)]
struct PinView {
    agent: String,
    model: String,
    account: String,
    placed_at: String,
    last_used_at: String,
    warm: bool,
    warm_until: String,
    runway_minutes: Option<u64>,
    binding_window: Option<String>,
    slow_down: Option<PinSlowDownView>,
    bind: Option<BindView>,
}

#[derive(Serialize)]
struct PinSlowDownView {
    factor: f64,
    speed: f64,
}

impl PinSlowDownView {
    fn of(entry: PinSlowDown) -> PinSlowDownView {
        PinSlowDownView {
            factor: entry.factor,
            speed: entry.speed,
        }
    }
}

/// What keeps a pin's session on its account and the request that started it. A bind that a registry before schema 16
/// stored as a flag holds no start, so it answers its class and five nulls until the pin's next conversation request
/// that is not portable gives it one.
#[derive(Serialize)]
pub(crate) struct BindView {
    class: &'static str,
    cause: Option<&'static str>,
    block_type: Option<String>,
    message_index: Option<u32>,
    since: Option<String>,
    request_id: Option<String>,
}

impl BindView {
    pub(crate) fn of(bind: &PinBind) -> BindView {
        let start = bind.start.as_ref();
        BindView {
            class: bind.class.as_str(),
            cause: start.map(|start| start.cause.kind.as_str()),
            block_type: start.and_then(|start| start.cause.block_type.clone()),
            message_index: start.and_then(|start| start.cause.message_index),
            since: start.map(|start| stamp(start.since)),
            request_id: start.map(|start| start.request_id.clone()),
        }
    }
}

/// The session read's answer. `pin`, `cache`, `runway`, `bind` and `last_request` are null together, where the main
/// agent holds neither a conversation pin nor a record.
#[derive(Serialize)]
struct Session {
    protocol: u32,
    now: String,
    action_sequence: u64,
    pin: Option<DisplayPinView>,
    cache: Option<CacheView>,
    runway: Option<RunwayView>,
    bind: Option<BindView>,
    last_request: Option<LastRequestView>,
    actions: Vec<ActionView>,
}

#[derive(Serialize)]
struct DisplayPinView {
    state: &'static str,
    agent: &'static str,
    model: String,
    account: String,
    funding: &'static str,
    tier: Option<String>,
    placed_at: Option<String>,
    last_used_at: String,
    /// The allowance read answers an entry with no open span too, and the line marks a slow-down period alone.
    slow_down: Option<PinSlowDownView>,
    hold: Option<HoldView>,
    agents: usize,
    agents_elsewhere: usize,
}

#[derive(Serialize)]
struct HoldView {
    reason: &'static str,
    until: String,
}

#[derive(Serialize)]
struct CacheView {
    state: &'static str,
    warm_until: String,
    cold_at: String,
    next_probe_at: Option<String>,
    last_probe_at: Option<String>,
    final_probe_at: Option<String>,
    stop: Option<StopView>,
}

#[derive(Serialize)]
struct StopView {
    reason: &'static str,
    limit_seconds: Option<i64>,
    break_even: bool,
}

impl StopView {
    fn of(stop: Stop) -> StopView {
        StopView {
            reason: stop.reason.as_str(),
            limit_seconds: stop.limit_ms.map(|ms| ms / 1_000),
            break_even: stop.break_even,
        }
    }
}

#[derive(Serialize)]
struct RunwayView {
    session_minutes: Option<u64>,
    cut_by_bind: bool,
    own: Option<OwnRunwayView>,
    best_move_minutes: Option<u64>,
    moves: Vec<MoveView>,
}

#[derive(Serialize)]
struct OwnRunwayView {
    minutes: Option<u64>,
    window: Option<String>,
    utilization: Option<f64>,
    ceiling: Option<f64>,
    reset_at: Option<String>,
}

#[derive(Serialize)]
struct MoveView {
    account: String,
    minutes: Option<u64>,
}

#[derive(Serialize)]
struct LastRequestView {
    at: String,
    cache_read_share: f64,
}

#[derive(Serialize)]
struct ActionView {
    seq: u64,
    at: String,
    #[serde(flatten)]
    kind: ActionKindView,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ActionKindView {
    BindEnded {
        class: &'static str,
        cause: Option<&'static str>,
    },
    Bound {
        class: &'static str,
        cause: Option<&'static str>,
        block_type: Option<String>,
        message_index: Option<u32>,
        own_minutes: Option<u64>,
        best_move_minutes: Option<u64>,
    },
    BoundAccountFull {
        window: String,
        state: &'static str,
        reset_at: Option<String>,
    },
    HoldEnded {
        reason: &'static str,
        window: String,
        requests: u64,
        waited_ms: i64,
        from: String,
        to: String,
    },
    HoldStarted {
        reason: &'static str,
        window: String,
        /// Left out for a slow-down period, which waits for no instant.
        #[serde(skip_serializing_if = "Option::is_none")]
        until: Option<String>,
    },
    KeepaliveStopped {
        reason: &'static str,
        break_even: bool,
        cold_at: String,
    },
    PinMoved {
        rule: &'static str,
        account: String,
        rewrite_tokens: u64,
        dropped_thinking_tokens: Option<u64>,
    },
}

async fn allowance(
    State(state): State<Arc<CompanionState>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let engine = &state.engine;
    let now = engine.now();
    let router = &engine.parts.router;
    for _ in 0..READ_ATTEMPTS {
        let snapshot = router.snapshot();
        let (key, session_id) = match admitted(
            &snapshot,
            &headers,
            now,
            query
                .as_deref()
                .and_then(session_id)
                .ok_or("invalid_identity"),
        ) {
            Ok(admitted) => admitted,
            Err(refused) => return refused,
        };
        let Some(pool) = snapshot.key_pool(&key.id) else {
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "router_unavailable");
        };
        let Ok((projections, pins)) = tokio::try_join!(
            router.projections(&pool.id),
            router.session_pins_standing(&key.id, key.created_at, session_id),
        ) else {
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "router_unavailable");
        };
        // The asks answer from the task's current snapshot, which a reload may have moved past this one. Revisions only
        // grow in the one cell both read, so an equal revision makes the authorization, the membership and the
        // projections one registry, as the selection path makes them.
        if router.snapshot().revision != snapshot.revision {
            continue;
        }
        let companion_key = &state.companion_key;
        // The entrypoint that the session used last names the regime that its next request most likely prices under.
        let entrypoint = pins
            .iter()
            .max_by_key(|standing| standing.pin.last_used_at)
            .and_then(|standing| standing.pin.entrypoint.clone());
        let body = Allowance {
            protocol: PROTOCOL,
            now: stamp(now),
            pool: PoolView {
                // A zero TTL keeps no pin past its request, whatever the mode reads.
                pinning: if pool.affinity_ttl_seconds == 0 {
                    "off"
                } else {
                    pool.affinity.mode.as_str()
                },
                strategy: pool.strategy.as_str(),
            },
            accounts: accounts(
                companion_key,
                &snapshot,
                pool,
                projections,
                entrypoint.as_deref(),
            ),
            pins: session_pins(companion_key, pins, now),
        };
        return json(
            StatusCode::OK,
            serde_json::to_string(&body).unwrap_or_default(),
        );
    }
    refusal(StatusCode::SERVICE_UNAVAILABLE, "router_unavailable")
}

/// The query is the one `session_id=<value>` pair. The value is taken as sent, never percent-decoded, and passes the
/// check a session header's id passes, so it names a session the way the relay pinned it.
fn session_id(query: &str) -> Option<&str> {
    query
        .strip_prefix("session_id=")
        .filter(|value| valid_id(value))
}

async fn session(
    State(state): State<Arc<CompanionState>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response {
    let engine = &state.engine;
    let now = engine.now();
    let router = &engine.parts.router;
    for _ in 0..READ_ATTEMPTS {
        let snapshot = router.snapshot();
        let (key, (session_id, after)) =
            match admitted(&snapshot, &headers, now, session_query(query.as_deref())) {
                Ok(admitted) => admitted,
                Err(refused) => return refused,
            };
        // The engine first: an action reaches the engine behind the change that made it, so the standing read after it
        // is never older than the newest action that the body hands the mod.
        let view = engine.session_view(
            &(key.id.clone(), session_id.to_string()),
            key.created_at,
            after,
            now,
        );
        let Ok(standing) = router
            .session_standing(&key.id, key.created_at, session_id)
            .await
        else {
            return refusal(StatusCode::SERVICE_UNAVAILABLE, "router_unavailable");
        };
        // As in the allowance read, an equal revision makes the authorization and the standing one registry.
        if router.snapshot().revision != snapshot.revision {
            continue;
        }
        let body = session_body(&state.companion_key, &snapshot, view, standing, now);
        return json(
            StatusCode::OK,
            serde_json::to_string(&body).unwrap_or_default(),
        );
    }
    refusal(StatusCode::SERVICE_UNAVAILABLE, "router_unavailable")
}

/// The session read's query: `session_id=<value>` as the allowance read takes it, with `&after=<number>` behind it or
/// nothing, or the code of its refusal. A remainder behind the value that is no such pair is a bad cursor.
fn session_query(query: Option<&str>) -> Result<(&str, Option<u64>), &'static str> {
    let query = query.ok_or("invalid_identity")?;
    let (pair, cursor) = match query.split_once('&') {
        Some((pair, cursor)) => (pair, Some(cursor)),
        None => (query, None),
    };
    let session_id = session_id(pair).ok_or("invalid_identity")?;
    let after = cursor
        .map(|cursor| {
            cursor
                .strip_prefix("after=")
                .and_then(|after| after.parse::<u64>().ok())
                .ok_or("invalid_cursor")
        })
        .transpose()?;
    Ok((session_id, after))
}

/// The key that the headers present with the read's parsed query, or the refusal of the read: the key's own first, then
/// the query's code, then the key's permission.
#[allow(clippy::result_large_err)]
fn admitted<'s, Q>(
    snapshot: &'s RegistrySnapshot,
    headers: &HeaderMap,
    now: i64,
    query: Result<Q, &'static str>,
) -> Result<(&'s ApiKeyRow, Q), Response> {
    // The relay's own resolution, so a revoked or expired key gets the same refusal here as on the messages route.
    let key = authenticated_key(snapshot, headers, now, &new_request_id())?;
    let query = query.map_err(|code| refusal(StatusCode::BAD_REQUEST, code))?;
    if !key.companion_permissions.allowance {
        return Err(refusal(StatusCode::FORBIDDEN, "companion_not_permitted"));
    }
    Ok((key, query))
}

fn refusal(status: StatusCode, code: &'static str) -> Response {
    tracing::debug!(code, "a read of the companion was refused");
    json(status, serde_json::json!({ "code": code }).to_string())
}

/// The pool's active members, each under its pseudonym and ordered by it, each window's word read under the regime that
/// `entrypoint` names.
fn accounts(
    companion_key: &CompanionKey,
    snapshot: &RegistrySnapshot,
    pool: &PoolRow,
    projections: Vec<AccountProjection>,
    entrypoint: Option<&str>,
) -> Vec<AccountView> {
    let mut accounts: Vec<AccountView> = projections
        .into_iter()
        .filter_map(|projection| {
            let row = snapshot.account(&projection.account_id)?;
            active(row, projection.obstacle.as_ref())
                .then(|| account_view(companion_key, snapshot, pool, row, projection, entrypoint))
        })
        .collect();
    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    accounts
}

/// Enabled, ready and not past its end. The row's state decides rather than the selector's obstacle, which holds
/// nothing against a `funding_required` account whose retry is due.
fn active(row: &AccountRow, obstacle: Option<&Obstacle>) -> bool {
    row.enabled && row.state == AccountState::Ready && !matches!(obstacle, Some(Obstacle::Ended))
}

fn account_view(
    companion_key: &CompanionKey,
    snapshot: &RegistrySnapshot,
    pool: &PoolRow,
    row: &AccountRow,
    projection: AccountProjection,
    entrypoint: Option<&str>,
) -> AccountView {
    let funding = funding(snapshot, &row.id);
    let words = &projection.regime_fit(entrypoint).windows;
    let windows = projection
        .windows
        .iter()
        .filter_map(|(window, w)| {
            let view = WindowView {
                utilization: w.predicted,
                horizon_at: w.wall.map(stamp),
                burn_per_hour: w.burn,
                demand_per_hour: w.demand,
                projected_at_horizon: w.projection,
                ceiling: w.ceiling,
                // Each regime's read words the windows that the projection holds, so no window is left out here.
                fit: words.get(window).copied()?,
                runway_minutes: runway_minutes(w.runway_ms),
            };
            Some((window.clone(), view))
        })
        .collect();
    let spend = projection
        .budget
        .into_iter()
        .filter_map(|budget| {
            Some(SpendView {
                period: budget.period,
                spent_usd: budget.spent_usd?,
                budget_usd: budget.budget_usd,
                period_end: stamp(budget.period_end?),
            })
        })
        .collect();
    AccountView {
        id: companion_key.pseudonym(&row.id),
        funding,
        tier: snapshot.priced_tier(&row.id).map(String::from),
        obstacle: projection.obstacle.as_ref().map(Obstacle::name),
        slow_down: projection.slow_down.map(|entry| AccountSlowDownView {
            factor: entry.factor,
            speed: entry.speed,
            since: entry.span.map(|span| stamp(span.since)),
        }),
        fable_line: projection
            .fable_line
            .filter(|_| pool.protect_fable_allowance != ProtectFableAllowance::Off),
        windows,
        spend,
    }
}

/// The funding word of the account under `account_id`, as the ledger reads an attempt on it at standard speed outside
/// overage.
fn funding(snapshot: &RegistrySnapshot, account_id: &str) -> &'static str {
    funding_of(
        snapshot.account(account_id).map(|row| row.kind),
        snapshot.usage_based(account_id),
        Some(false),
        Speed::Standard,
    )
    .as_str()
}

/// The asking session's pins, ordered by agent, then model.
fn session_pins(companion_key: &CompanionKey, pins: Vec<PinStanding>, now: i64) -> Vec<PinView> {
    let mut pins: Vec<PinView> = pins
        .into_iter()
        .map(|standing| {
            let pin = &standing.pin;
            PinView {
                agent: pin.agent_id.clone(),
                model: pin.model.clone(),
                account: companion_key.pseudonym(&pin.account_id),
                placed_at: stamp(pin.created_at),
                last_used_at: stamp(pin.last_used_at),
                warm: warm(pin, now),
                warm_until: stamp(warm_until(pin)),
                runway_minutes: runway_minutes(standing.runway_ms),
                binding_window: standing.binding,
                slow_down: standing.slow_down.map(PinSlowDownView::of),
                bind: pin.bind.as_ref().map(BindView::of),
            }
        })
        .collect();
    pins.sort_by(|a, b| (&a.agent, &a.model).cmp(&(&b.agent, &b.model)));
    pins
}

/// The session read's answer from the engine's view and the routing task's standing of the session.
fn session_body(
    companion_key: &CompanionKey,
    snapshot: &RegistrySnapshot,
    view: SessionRead,
    standing: SessionStanding,
    now: i64,
) -> Session {
    let actions = view
        .actions
        .into_iter()
        .map(|action| action_view(companion_key, action))
        .collect();
    let mut body = Session {
        protocol: PROTOCOL,
        now: stamp(now),
        action_sequence: view.action_sequence,
        pin: None,
        cache: None,
        runway: None,
        bind: None,
        last_request: None,
        actions,
    };
    let Some(display) = standing.display else {
        return body;
    };
    let (model, account_id, placed_at, last_used_at, bind) = match &display.row {
        DisplayRow::Live(pin) => (
            &pin.model,
            &pin.account_id,
            Some(pin.created_at),
            pin.last_used_at,
            pin.bind.as_ref(),
        ),
        DisplayRow::Lapsed(record) => (
            &record.model,
            &record.account_id,
            None,
            record.last_used_at,
            record.bind.as_ref(),
        ),
    };
    // The engine keeps one recipe per agent and the router one pin per agent and model, so a plan of another model
    // warms another entry than the display pin's.
    let plan = view
        .plan
        .filter(|plan| plan.model.as_ref().is_none_or(|planned| planned == model));
    let last_probe_at = plan.as_ref().and_then(|plan| plan.last_probe_at).map(stamp);
    let stop = plan.as_ref().map(|plan| StopView::of(plan.stop));
    let cache = match &display.row {
        DisplayRow::Live(pin) => {
            let warm = warm(pin, now);
            let warm_until = warm_until(pin);
            // A slow probe across the entry's expiry, or the second before the lapse, leaves a plan with probes beside a
            // cold row, and its cold instant would lie ahead of a cold cache.
            let probing = plan.filter(|plan| warm && plan.cold_at.is_some());
            CacheView {
                state: if warm { "warm" } else { "cold" },
                warm_until: stamp(warm_until),
                cold_at: stamp(
                    probing
                        .as_ref()
                        .and_then(|plan| plan.cold_at)
                        .unwrap_or(warm_until),
                ),
                next_probe_at: probing
                    .as_ref()
                    .and_then(|plan| plan.next_probe_at)
                    .map(stamp),
                last_probe_at,
                final_probe_at: probing
                    .as_ref()
                    .and_then(|plan| plan.final_probe_at)
                    .map(stamp),
                stop,
            }
        }
        DisplayRow::Lapsed(record) => CacheView {
            state: "cold",
            warm_until: stamp(record.cold_at),
            cold_at: stamp(record.cold_at),
            next_probe_at: None,
            last_probe_at,
            final_probe_at: None,
            stop,
        },
    };
    let best_move_ms = longest_runway(display.moves.iter().map(|m| m.runway_ms));
    let best_move_minutes = runway_minutes(best_move_ms);
    let (session_minutes, cut_by_bind) = session_runway(
        display.own.as_ref().map_or(Some(0), |own| own.runway_ms),
        best_move_ms,
        bind.is_some_and(|bind| bind.class == BindClass::Hold),
    );
    let mut moves: Vec<MoveView> = display
        .moves
        .iter()
        .map(|m| MoveView {
            account: companion_key.pseudonym(&m.account_id),
            minutes: runway_minutes(m.runway_ms),
        })
        .collect();
    moves.sort_by(|a, b| a.account.cmp(&b.account));
    body.pin = Some(DisplayPinView {
        state: match display.row {
            DisplayRow::Live(_) => "live",
            DisplayRow::Lapsed(_) => "lapsed",
        },
        agent: MAIN_AGENT,
        model: model.clone(),
        account: companion_key.pseudonym(account_id),
        funding: funding(snapshot, account_id),
        tier: snapshot.priced_tier(account_id).map(String::from),
        placed_at: placed_at.map(stamp),
        last_used_at: stamp(last_used_at),
        slow_down: display
            .slow_down
            .filter(|entry| entry.slowed)
            .map(PinSlowDownView::of),
        hold: display.hold_until.map(|until| HoldView {
            reason: HoldReason::Reset.as_str(),
            until: stamp(until),
        }),
        agents: standing.agents,
        agents_elsewhere: standing.agents_elsewhere,
    });
    body.cache = Some(cache);
    body.runway = Some(RunwayView {
        session_minutes,
        cut_by_bind,
        own: display.own.map(|own| {
            let window = own.window;
            OwnRunwayView {
                minutes: runway_minutes(own.runway_ms),
                window: window.as_ref().map(|w| w.window.clone()),
                utilization: window.as_ref().map(|w| w.utilization),
                ceiling: window.as_ref().map(|w| w.ceiling),
                reset_at: window.and_then(|w| w.reset_at).map(stamp),
            }
        }),
        best_move_minutes,
        moves,
    });
    body.bind = bind.map(BindView::of);
    body.last_request = display.last_request.map(|last| LastRequestView {
        at: stamp(last.at),
        cache_read_share: last.cache_read_share,
    });
    body
}

/// One action with the members of its kind, its account under the pseudonym of the allowance read.
fn action_view(companion_key: &CompanionKey, action: Action) -> ActionView {
    let kind = match action.kind {
        ActionKind::KeepaliveStopped {
            reason,
            break_even,
            cold_at,
        } => ActionKindView::KeepaliveStopped {
            reason: reason.as_str(),
            break_even,
            cold_at: stamp(cold_at),
        },
        ActionKind::Pin(PinActionKind::BindEnded { class, cause }) => ActionKindView::BindEnded {
            class: class.as_str(),
            cause: cause.map(|cause| cause.as_str()),
        },
        ActionKind::Pin(PinActionKind::Bound {
            bind,
            own_ms,
            best_move_ms,
        }) => {
            let BindView {
                class,
                cause,
                block_type,
                message_index,
                ..
            } = BindView::of(&bind);
            ActionKindView::Bound {
                class,
                cause,
                block_type,
                message_index,
                own_minutes: runway_minutes(own_ms),
                best_move_minutes: runway_minutes(best_move_ms),
            }
        }
        ActionKind::Pin(PinActionKind::BoundAccountFull {
            window,
            state,
            reset_at,
        }) => ActionKindView::BoundAccountFull {
            window,
            state: match state {
                FullState::Ceiling => "ceiling",
                FullState::Spent => "spent",
            },
            reset_at: reset_at.map(stamp),
        },
        ActionKind::Pin(PinActionKind::HoldEnded {
            reason,
            window,
            requests,
            waited_ms,
            from,
            to,
        }) => ActionKindView::HoldEnded {
            reason: reason.as_str(),
            window,
            requests,
            waited_ms,
            from: stamp(from),
            to: stamp(to),
        },
        ActionKind::Pin(PinActionKind::HoldStarted {
            reason,
            window,
            until,
        }) => ActionKindView::HoldStarted {
            reason: reason.as_str(),
            window,
            until: until.map(stamp),
        },
        ActionKind::Pin(PinActionKind::PinMoved {
            rule,
            account_id,
            rewrite_tokens,
            dropped_thinking_tokens,
        }) => ActionKindView::PinMoved {
            rule,
            account: companion_key.pseudonym(&account_id),
            rewrite_tokens,
            dropped_thinking_tokens,
        },
    };
    ActionView {
        seq: action.seq,
        at: stamp(action.at),
        kind,
    }
}

/// The session's runway in minutes and whether a bind of the hold class cut it, from the own runway and the best move's
/// in milliseconds, where `None` is unbounded. A bind of the hold class keeps the pin on its account, so the session's
/// runway is the own one. Else the session can move to the account with the best runway, and the longer of the two
/// stands. The cut compares the whole minutes that the body answers, so the body never marks a cut between two equal
/// figures.
fn session_runway(
    own_ms: Option<i64>,
    best_move_ms: Option<i64>,
    hold: bool,
) -> (Option<u64>, bool) {
    let own = runway_minutes(own_ms);
    let longest = runway_minutes(longest_runway([own_ms, best_move_ms]));
    if hold {
        (own, longest != own)
    } else {
        (longest, false)
    }
}

/// The router's runway in whole minutes, floored, a window's and a pin's alike. The router answers the milliseconds and
/// whether the runway is bounded, so the route adds no rule of its own.
fn runway_minutes(runway_ms: Option<i64>) -> Option<u64> {
    runway_ms.map(|ms| u64::try_from(ms / MINUTE_MS).unwrap_or(0))
}

/// `ms` in RFC 3339 at UTC, held inside jiff's range so a field the contract types as a time is always one.
fn stamp(ms: i64) -> String {
    Timestamp::from_millisecond(ms)
        .unwrap_or(if ms < 0 {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        })
        .to_string()
}

#[cfg(test)]
mod tests {
    #[test]
    fn session_runway() {
        assert_eq!(
            super::session_runway(Some(48 * 60_000), Some(330 * 60_000), true),
            (Some(48), true),
            "a hold keeps the session on its own runway"
        );
        assert_eq!(
            super::session_runway(Some(95 * 60_000), Some(380 * 60_000), false),
            (Some(380), false),
            "with no hold the session can move"
        );
        assert_eq!(
            super::session_runway(Some(95 * 60_000), None, false),
            (None, false),
            "an unbounded move stands above a number"
        );
        assert_eq!(
            super::session_runway(None, Some(380 * 60_000), true),
            (None, false),
            "an unbounded own runway is cut by nothing"
        );
        assert_eq!(
            super::session_runway(Some(48 * 60_000), Some(48 * 60_000), true),
            (Some(48), false),
            "a hold cuts nothing beside a move of the same length"
        );
        assert_eq!(
            super::session_runway(Some(48 * 60_000 + 10_000), Some(48 * 60_000 + 50_000), true),
            (Some(48), false),
            "a hold cuts nothing beside a move that is longer by seconds within the same minute"
        );
    }
}
