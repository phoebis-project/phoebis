//! The `/admin` surface: one gate in front of every route, then the account, pairing, usage, and system
//! handlers.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{FromRequestParts, MatchedPath, Path, Query, Request, State};
use axum::http::header::{
    AUTHORIZATION, CONTENT_LENGTH, COOKIE, HOST, ORIGIN, SET_COOKIE, TRANSFER_ENCODING,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{from_fn_with_state, map_response, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Extension, Json, Router};
use phoebis_ledger::{asked, lead_over_pace, QuotaPoll};
use phoebis_oauth::{
    authorization_url, control_request, ephemeral_port, exchange_body, grant_states,
    loopback_redirect_uri, parse_profile, parse_token_response, resets_left, CallbackInput, Claim,
    ClaimOutcome, ClaimRefusal, ClaimReply, ControlKind, LimitResets, LoginKind, OauthError,
    PairingError, PairingSession, PairingStatus, PendingIdentity, PollOutcome, PollStatus,
    ProfileResponse, Started, UsageSnapshot, UsageWindow, FABLE_WINDOW_KEY,
};
use phoebis_relay::{is_json, DiscoveryError};
use phoebis_routing::{
    account_window_id, is_plan_window, AccountProjection, MemberSpend, OverageEvidence,
    ReloadError, SpendResetSource, SpendWindow, UtilizationSample, WindowProjection, WindowReading,
    FIVE_HOUR, SEVEN_DAY, SEVEN_DAY_FABLE,
};
use phoebis_store::{
    answers_stamp_token, limit_resets_token, stamp_token, AccountExtras, AccountKind, AccountRow,
    AccountState, ApiKeyRow, CooldownRow, CredentialStanding, Feature, Identity, NewBundle,
    PoolMember, PoolRow, Settled, StateCause, StoreError,
};
use phoebis_transport::response::ResponseHead;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use utoipa::{Modify, OpenApi, ToSchema};
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::openapi::{ErrorBody, RegistryUnavailable, StorageFailure};
use crate::session::{Authenticated, PERSISTENT_LIFE};
use crate::{
    accounts, analytics, attention, dashboard, guardrails, keepalive, keys, models, on_store,
    openapi, pools, pricing, readiness, requests, sessions, settings, tls, AdminState,
    ClaimRunning, LoginError, NewAccount,
};

/// Covers a slow control-plane answer without letting one stalled exchange hold an admin request open
/// for minutes.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);

const COOKIE_NAME: &str = "phoebis_admin";

/// Only the admin API's routes need the session, so the browser sends it there alone. Page scripts cannot read it, so
/// an injected script cannot carry the token off, and a request another site starts goes without it, so a cross-site
/// page cannot use the login.
const COOKIE_ATTRIBUTES: &str = "Path=/admin; HttpOnly; SameSite=Strict";

const LOGIN_PATH: &str = "/admin/session";

/// The route table and the document its registrations build, with no state bound, so the path count reads the
/// document without an `AdminState`.
pub(crate) fn parts() -> (Router<Arc<AdminState>>, utoipa::openapi::OpenApi) {
    let (router, mut api) = OpenApiRouter::with_openapi(openapi::Document::openapi())
        .routes(routes!(list_accounts, accounts::create))
        .routes(routes!(show_account, accounts::patch, accounts::remove))
        .routes(routes!(accounts::clear_funding))
        .routes(routes!(accounts::clear_cooldown))
        .routes(routes!(disconnect))
        .routes(routes!(pause))
        .routes(routes!(accounts::catalog))
        .routes(routes!(accounts::quota))
        .routes(routes!(resume))
        .routes(routes!(usage_latest))
        .routes(routes!(usage_refresh))
        .routes(routes!(limit_resets_read))
        .routes(routes!(limit_reset_use))
        .routes(routes!(verify))
        .routes(routes!(analytics::accounts))
        .routes(routes!(analytics::breakdown))
        .routes(routes!(analytics::budgets))
        .routes(routes!(analytics::burn))
        .routes(routes!(analytics::guardrails))
        .routes(routes!(analytics::placements))
        .routes(routes!(analytics::reconciliations))
        .routes(routes!(analytics::refusal_categories))
        .routes(routes!(analytics::rewrites))
        .routes(routes!(analytics::series))
        .routes(routes!(analytics::unused_allowance))
        .routes(routes!(attention::show))
        .routes(routes!(dashboard::show))
        .routes(routes!(guardrails::list, guardrails::create))
        .routes(routes!(guardrails::presets))
        .routes(routes!(guardrails::test))
        .routes(routes!(
            guardrails::show,
            guardrails::patch,
            guardrails::remove
        ))
        .routes(routes!(keepalive::overview))
        .routes(routes!(keepalive::recipes))
        .routes(routes!(keys::list, keys::create))
        .routes(routes!(keys::patch, keys::remove))
        .routes(routes!(models::key_models))
        .routes(routes!(keys::revoke))
        .routes(routes!(keys::rotate))
        .routes(routes!(crate::ledger::replay_parked))
        .routes(routes!(pairing_start))
        .routes(routes!(pairing_show, pairing_cancel))
        .routes(routes!(pairing_callback))
        .routes(routes!(pairing_confirm))
        .routes(routes!(pools::list, pools::create))
        .routes(routes!(pools::patch, pools::remove))
        .routes(routes!(pools::set_members))
        .routes(routes!(pools::traffic))
        .routes(routes!(pools::pins))
        .routes(routes!(pricing::show))
        .routes(routes!(crate::feature_calls::list))
        .routes(routes!(requests::list))
        .routes(routes!(requests::show))
        .routes(routes!(requests::bodies))
        .routes(routes!(crate::routing_log::record))
        .routes(routes!(crate::routing_log::list))
        .routes(routes!(whoami, login, logout))
        .routes(routes!(sessions::list))
        .routes(routes!(sessions::costs))
        .routes(routes!(settings::show))
        .routes(routes!(system))
        .routes(routes!(tls::reload))
        .route("/admin", any(unknown_admin_route))
        .route("/admin/{*rest}", any(unknown_admin_route))
        .split_for_parts();
    openapi::Examples.modify(&mut api);
    openapi::QueryRefusals.modify(&mut api);
    (router, api)
}

pub fn router(state: Arc<AdminState>) -> Router {
    let (router, api) = parts();
    let document = Bytes::from(api.to_json().expect("the admin document serializes"));
    let build = openapi::build_value(state.build);
    router
        .layer(from_fn_with_state(state.clone(), gate))
        .route(
            openapi::DOCUMENT_PATH,
            get(move || {
                let document = document.clone();
                async move { openapi::document(document) }
            }),
        )
        .layer(map_response(move |response: Response| {
            let build = build.clone();
            async move { answer_headers(response, build) }
        }))
        .with_state(state)
}

/// How many paths the served document holds, read off the document itself, so the merged-app test asserts the
/// router serves the admin crate's document rather than a figure written twice.
pub fn path_count() -> usize {
    parts().1.paths.paths.len()
}

/// Who is calling, as the gate resolved them: the handle that names this admin session in pairing
/// ownership and in the mutation log, and the credential that admitted it. The cookie or bearer that produced it
/// never leaves the gate.
#[derive(Clone)]
pub(crate) struct Caller {
    pub session_id: String,
    /// `"bearer"` or `"session"`.
    pub credential: &'static str,
    /// A kept login's token the gate verified. False for a map session and the bearer, so only a verified token
    /// moves the session epoch at a logout.
    pub persistent: bool,
}

/// The session id every bearer caller carries, so a pairing one scripted call starts the next confirms.
pub(crate) const BEARER_SESSION_ID: &str = "bearer";

/// The id a create handler made, which its path does not carry; read by the mutation log.
#[derive(Clone)]
pub(crate) struct CreatedId(pub String);

/// The entity and id a handler names to the mutation log itself, ahead of what the route's path says: the confirm
/// of a pairing started with `new` names the account it created, not the session its path carries.
#[derive(Clone)]
pub(crate) struct LoggedEntity(pub &'static str, pub String);

/// Authentication, the origin check and the mutation log for every route at once, so no handler can be added that
/// quietly skips one of them.
async fn gate(State(state): State<Arc<AdminState>>, mut request: Request, next: Next) -> Response {
    let method = request.method().clone();
    let mutation = is_mutation(&method);
    // The matched pattern names the route in the line; the request's own path supplies the id's segment.
    let route = request.extensions().get::<MatchedPath>().map_or_else(
        || request.uri().path().to_string(),
        |m| m.as_str().to_string(),
    );
    let path = request.uri().path().to_string();
    let (caller, response) = match admit(&state, &method, &path, &mut request) {
        None => {
            let caller = request.extensions().get::<Caller>().cloned();
            // Taken out before the handler runs, so the renewed token never reaches a handler.
            let renewal = request.extensions_mut().remove::<Renewal>();
            let mut response = next.run(request).await;
            if let Some(Renewal(cookie)) = renewal {
                response.headers_mut().append(SET_COOKIE, cookie);
            }
            (caller, response)
        }
        Some(refusal) => (None, refusal),
    };
    if mutation {
        log_mutation(&method, &route, &path, caller.as_ref(), &response);
    }
    response
}

/// The headers every admin answer carries, the gate's refusals and the document's answer among them, set by the
/// layer outside both.
fn answer_headers(response: Response, build: HeaderValue) -> Response {
    // An admin answer describes credentials and usage, so a cache between the browser and this process has no
    // business holding any of it, and a browser has no business reading a body as anything but its type.
    let mut response = phoebis_relay::no_store(response);
    let headers = response.headers_mut();
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // On refusals too, so a console that compares it to its own bundle's commit reads it before any login.
    headers.insert(HeaderName::from_static(openapi::BUILD_HEADER), build);
    response
}

fn is_mutation(method: &Method) -> bool {
    matches!(
        *method,
        Method::DELETE | Method::PATCH | Method::POST | Method::PUT
    )
}

/// The trail of what the operator changed lives in the host's journal and nowhere else, so the line carries what
/// an operator reading it needs and nothing a log must not hold: no body, no query string, no secret, no cookie.
fn log_mutation(
    method: &Method,
    route: &str,
    path: &str,
    caller: Option<&Caller>,
    response: &Response,
) {
    let (entity, id) = match response.extensions().get::<LoggedEntity>() {
        Some(LoggedEntity(entity, id)) => (*entity, Some(id.clone())),
        None => entity_of(route, path, response.extensions().get::<CreatedId>()),
    };
    let status = response.status().as_u16();
    let id = id.as_deref().unwrap_or("-");
    match caller {
        Some(caller) => tracing::info!(
            %method, %route, status, %entity, %id, credential = %caller.credential,
            session = %caller.session_id, "admin mutation"
        ),
        None => tracing::info!(
            %method, %route, status, %entity, %id, credential = %"none", "admin mutation"
        ),
    }
}

/// The entity a mutation touched, read off the route's own kind segment, and its id: the path's segment where
/// the pattern names one, else the id a create handler left on its answer.
fn entity_of(
    route: &str,
    path: &str,
    created: Option<&CreatedId>,
) -> (&'static str, Option<String>) {
    let pattern: Vec<&str> = route.split('/').collect();
    let actual: Vec<&str> = path.split('/').collect();
    let segment = |name: &str| {
        pattern
            .iter()
            .position(|s| *s == name)
            .and_then(|i| actual.get(i))
            .map(|s| s.to_string())
    };
    let created = created.map(|c| c.0.clone());
    match pattern.get(2).copied() {
        Some("accounts") => ("account", segment("{id}").or(created)),
        Some("guardrails") => ("guardrail", segment("{id}").or(created)),
        Some("keys") => ("key", segment("{id}").or(created)),
        Some("ledger") => ("ledger", None),
        Some("pools") => ("pool", segment("{id}").or(created)),
        Some("oauth") => ("pairing", segment("{id}").or(created)),
        Some("session") => ("admin_session", None),
        _ => ("none", None),
    }
}

/// `None` admits the request; anything else is the refusal to answer with.
fn admit(
    state: &AdminState,
    method: &Method,
    path: &str,
    request: &mut Request,
) -> Option<Response> {
    let mutation = is_mutation(method);
    let login = *method == Method::POST && path == LOGIN_PATH;
    let logout = *method == Method::DELETE && path == LOGIN_PATH;

    // A bearer is the operator's own hand: a browser cannot attach `Authorization` to a cross-site request without a
    // preflight the admin API never answers, so the Origin check is the cookie's and not the bearer's. The login
    // route stays the cookie's door and ignores a bearer on it.
    let bearer = (!login)
        .then(|| presented_bearer(request.headers()))
        .flatten();
    // A browser attaches `Origin` to every cross-site write. A presented `Origin` must name the request's own `Host`,
    // since another authority is another page on this host driving the console, while a request with no `Origin`
    // (curl, a subcommand, the health probe) is the operator's own hand. Where this listener terminates TLS, or a
    // front says the browser's leg does, the `Origin` must be `https://` too: a page on this host over plain HTTP
    // could otherwise drive a bodiless write with a cookie some browsers send across schemes. A front that
    // terminates TLS passes `Host` through beside `X-Forwarded-Proto`, so both headers name the front, and a forged
    // header on a plain listener only costs the forger the `http://` origin it would need. The login is checked
    // too: a forced login is the one mutation an unauthenticated caller can reach.
    if bearer.is_none() && mutation {
        if let Some(origin) = request.headers().get(ORIGIN) {
            let host = request
                .headers()
                .get(HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            let https_only = state.tls || forwarded_https(request.headers());
            // An `Origin` with a byte outside ASCII, which `to_str` refuses, is still a presented one: read as
            // absent, it would pass as the operator's own hand.
            if !origin
                .to_str()
                .is_ok_and(|origin| same_authority(origin, host, https_only))
            {
                return Some(failure(StatusCode::FORBIDDEN, "origin is not allowed"));
            }
        }
    }
    // A cross-site `fetch` may carry `text/plain` without a preflight; requiring the JSON media type on a
    // body-carrying mutation makes every such write a preflighted one, which the browser refuses without
    // CORS headers. The login is a mutation too.
    let with_body = matches!(*method, Method::PATCH | Method::POST | Method::PUT);
    if with_body && carries_body(request.headers()) && !is_json(request.headers()) {
        return Some(failure(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "content type must be application/json",
        ));
    }

    if login {
        return None;
    }

    if let Some(bearer) = bearer {
        return match state.sessions.bearer(&bearer, (state.clock)()) {
            Ok(()) => {
                request.extensions_mut().insert(Caller {
                    session_id: BEARER_SESSION_ID.to_string(),
                    credential: "bearer",
                    persistent: false,
                });
                None
            }
            Err(error) => Some(login_refusal(error)),
        };
    }

    let session = presented_cookie(request.headers())
        .and_then(|cookie| state.sessions.authenticate(&cookie, (state.clock)()));
    match session {
        Some(Authenticated::Map { id }) => {
            request.extensions_mut().insert(Caller {
                session_id: id,
                credential: "session",
                persistent: false,
            });
            None
        }
        Some(Authenticated::Persistent { id, renewed_cookie }) => {
            // The logout answers its clear alone: a renewal beside it would leave the browser a live token.
            if !logout {
                let secure = state.tls || forwarded_https(request.headers());
                // A base64url token and fixed attributes always make a header value. Were one ever refused, the
                // answer would go without its renewal and the presented token would stay valid to its own end.
                if let Ok(cookie) = HeaderValue::from_str(&kept_cookie(&renewed_cookie, secure)) {
                    request.extensions_mut().insert(Renewal(cookie));
                }
            }
            request.extensions_mut().insert(Caller {
                session_id: id,
                credential: "session",
                persistent: true,
            });
            None
        }
        // A tab holding a dead cookie still needs the browser's copy cleared, so the logout answers it rather
        // than the gate refusing it.
        None if logout => None,
        None => Some(failure(StatusCode::UNAUTHORIZED, "no admin session")),
    }
}

/// `origin` names the request's own authority: its scheme stripped, the rest equals `host` ignoring case. Under
/// `https_only` the scheme must be `https`, the rule when the listener terminates TLS or a front reports that the
/// browser's leg does, since a page on this host over plain HTTP could otherwise drive a bodiless write with a
/// cookie some browsers send across schemes; a plain listener behind no front admits either scheme.
pub(crate) fn same_authority(origin: &str, host: &str, https_only: bool) -> bool {
    let http = (!https_only)
        .then(|| origin.get(..7))
        .flatten()
        .filter(|p| p.eq_ignore_ascii_case("http://"))
        .map(|_| &origin[7..]);
    let authority = http.or_else(|| {
        origin
            .get(..8)
            .filter(|p| p.eq_ignore_ascii_case("https://"))
            .map(|_| &origin[8..])
    });
    authority.is_some_and(|a| !a.is_empty() && a.eq_ignore_ascii_case(host))
}

/// Whether the request carries a body a browser would attach a real `Content-Type` to: a `Content-Length` past
/// zero, or any `Transfer-Encoding` (chunked bodies never announce a length).
fn carries_body(headers: &HeaderMap) -> bool {
    let has_length = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > 0);
    has_length || headers.contains_key(TRANSFER_ENCODING)
}

/// Whether a front's word says the browser's leg is TLS: the first comma-separated value of `X-Forwarded-Proto`,
/// case-insensitively `https`. A plain-HTTP forger earns a cookie its browser never returns over `http://`.
pub(crate) fn forwarded_https(headers: &HeaderMap) -> bool {
    headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(',').next())
        .is_some_and(|first| first.trim().eq_ignore_ascii_case("https"))
}

/// The value of `Authorization: Bearer ...` when the header carries that scheme (case-insensitive), trimmed.
pub(crate) fn presented_bearer(headers: &HeaderMap) -> Option<String> {
    let header = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, value) = header.trim_start().split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| value.trim().to_string())
}

fn presented_cookie(headers: &HeaderMap) -> Option<String> {
    let header = headers.get(COOKIE)?.to_str().ok()?;
    header.split(';').find_map(|pair| {
        pair.trim()
            .strip_prefix(COOKIE_NAME)
            .and_then(|rest| rest.strip_prefix('='))
            .map(str::to_string)
    })
}

/// The `Set-Cookie` a kept login's answer carries, the gate's handoff from `admit` to the answer.
#[derive(Clone)]
struct Renewal(HeaderValue);

/// The login's attributes with the token's 30 days as `Max-Age`, so the browser keeps the cookie as long as the
/// router would verify it.
fn kept_cookie(token: &str, secure: bool) -> String {
    session_cookie(token, Some(PERSISTENT_LIFE.as_secs()), secure)
}

fn session_cookie(value: &str, max_age: Option<u64>, secure: bool) -> String {
    let mut cookie = format!("{COOKIE_NAME}={value}; {COOKIE_ATTRIBUTES}");
    if let Some(seconds) = max_age {
        cookie.push_str(&format!("; Max-Age={seconds}"));
    }
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// The login's body.
#[derive(serde::Deserialize, ToSchema)]
pub(crate) struct LoginInput {
    /// The admin secret.
    pub secret: String,
    /// Keep the login for 30 days from its last read, across a restart, until a secret rotation or a logout of a kept
    /// login. False or absent, the session lives 15 minutes idle and 12 hours in all.
    #[serde(default)]
    #[schema(default = false)]
    pub stay_logged_in: bool,
}

/// Whether the cookie the console holds still names a session, by the id pairing ownership uses, never by the
/// cookie value.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionView {
    /// True for a login that asked to stay, false for a plain login and for a bearer caller.
    pub persistent: bool,
    /// The session's id as pairing ownership and the mutation log name it, the same across a kept login's renewals.
    /// `bearer` for a bearer caller.
    #[schema(example = "bearer")]
    pub session_id: String,
}

/// Log in with the admin secret.
///
/// No session required: this is the login itself. The answer sets the `phoebis_admin` cookie, with `Secure` when
/// the admin listener terminates TLS or the request carries `X-Forwarded-Proto: https`, and carries no body. See
/// `GET /admin/session` for what the session answers afterwards. A bearer on this operation is ignored: the login
/// stays the cookie's door.
#[utoipa::path(
    post,
    path = "/admin/session",
    operation_id = "session_login",
    tag = "Session",
    request_body(content = LoginInput, description = "The admin secret, and `stay_logged_in` for a login that stays", content_type = "application/json"),
    responses(
        (status = 204, description = "Logged in. The `phoebis_admin` cookie is set and the answer carries no body.",
            headers(("Set-Cookie" = String, description = "`phoebis_admin=<token>; Path=/admin; HttpOnly; SameSite=Strict`, with `; Secure` where the admin listener terminates TLS or the request carries `X-Forwarded-Proto: https`. The session lives 15 minutes idle and 12 hours in all. With `stay_logged_in` true the token is signed and the cookie carries `; Max-Age=2592000` before any `; Secure`: the session lives 30 days from its last read, across a restart, every answer to it but its logout's sets a renewed cookie of the same shape and life, and a secret rotation or a logout of a kept login ends it."))),
        (status = 400, description = "`body must carry a secret`", body = ErrorBody, example = json!({"error": "body must carry a secret"})),
        (status = 401, description = "`secret does not match`", body = ErrorBody, example = json!({"error": "secret does not match"})),
        (status = 429, description = "`too many failed logins, try again in a minute`", body = ErrorBody, example = json!({"error": "too many failed logins, try again in a minute"})),
    ),
    security(),
)]
async fn login(State(state): State<Arc<AdminState>>, headers: HeaderMap, body: Bytes) -> Response {
    let Ok(input) = serde_json::from_slice::<LoginInput>(&body) else {
        return failure(StatusCode::BAD_REQUEST, "body must carry a secret");
    };
    let now = (state.clock)();
    let secure = state.tls || forwarded_https(&headers);
    let login = if input.stay_logged_in {
        state
            .sessions
            .login_persistent(&input.secret, now)
            .map(|token| kept_cookie(&token, secure))
    } else {
        state
            .sessions
            .login(&input.secret, now)
            .map(|cookie| session_cookie(&cookie, None, secure))
    };
    match login {
        Ok(attributes) => set_cookie(StatusCode::NO_CONTENT, &attributes),
        Err(error) => login_refusal(error),
    }
}

/// End the caller's own session.
///
/// The gate admits this operation without a live session: a cookie that names no session, an expired one included,
/// answers the same `204` and the same clear, so a tab holding a dead cookie can still drop it. The logout of a kept
/// login ends every kept login of the install, on this process and after a restart.
#[utoipa::path(
    delete,
    path = "/admin/session",
    operation_id = "session_logout",
    tag = "Session",
    responses(
        (status = 204, description = "The session is ended and the browser's cookie cleared. A kept login's logout ends every kept login, each browser's included, and the answer carries the clear alone.",
            headers(("Set-Cookie" = String, description = "`phoebis_admin=; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=0`, with `; Secure` where the admin listener terminates TLS or the request carries `X-Forwarded-Proto: https`"))),
        (status = 500, response = StorageFailure),
    ),
    security(),
)]
async fn logout(
    State(state): State<Arc<AdminState>>,
    caller: Option<Extension<Caller>>,
    headers: HeaderMap,
) -> Response {
    // The gate's verdict alone moves the epoch: it admits this route with no live session, so a cookie that only
    // looks like a token must end nothing.
    if caller.is_some_and(|Extension(caller)| caller.persistent) {
        // A refused bump leaves the kept logins valid, so the answer says the logout failed.
        if let Err(error) = on_store(&state, |state| state.sessions.logout_persistent()).await {
            return store_failure(error);
        }
    }
    if let Some(cookie) = presented_cookie(&headers) {
        state.sessions.logout(&cookie);
    }
    // Clearing the browser's copy as well keeps a logged-out tab from presenting a cookie this process
    // would only reject.
    let secure = state.tls || forwarded_https(&headers);
    set_cookie(StatusCode::NO_CONTENT, &session_cookie("", Some(0), secure))
}

/// Whether the cookie the console holds still names a session.
///
/// Answers `session_id`, the id pairing ownership uses, never the cookie value, and `persistent`, true for a login
/// that asked to stay. A bearer caller answers `session_id` `bearer` and `persistent` false.
#[utoipa::path(
    get,
    path = "/admin/session",
    operation_id = "session_show",
    tag = "Session",
    responses((status = 200, description = "The session's id", body = SessionView)),
)]
async fn whoami(Extension(caller): Extension<Caller>) -> Response {
    Json(SessionView {
        persistent: caller.persistent,
        session_id: caller.session_id,
    })
    .into_response()
}

/// List the accounts.
#[utoipa::path(
    get,
    path = "/admin/accounts",
    operation_id = "accounts_list",
    tag = "Accounts",
    responses(
        (status = 200, description = "The accounts.", body = AccountList),
        (status = 500, response = StorageFailure),
    ),
)]
async fn list_accounts(State(state): State<Arc<AdminState>>) -> Response {
    // One read, so a row and its extras are one state of the registry.
    let read = on_store(&state, |state| match state.store.accounts_with_extras() {
        Ok(pairs) => {
            let (rows, extras): (Vec<_>, BTreeMap<_, _>) = pairs
                .into_iter()
                .map(|(row, extras)| {
                    let id = row.id.clone();
                    (row, (id, extras))
                })
                .unzip();
            Ok((rows, Ok(extras)))
        }
        // The joined read fails whole on one row whose extras do not decode, so the list takes its rows alone and still
        // answers every account.
        Err(error) => state.store.accounts().map(|rows| (rows, Err(error))),
    })
    .await;
    let (rows, extras) = match read {
        Ok(read) => read,
        Err(error) => return store_failure(error),
    };
    // One ask for what every row shares: the router and the ledger each answer once for the whole list.
    let ctx = account_context(&state, &rows, extras).await;
    let mut accounts = Vec::with_capacity(rows.len());
    for row in &rows {
        accounts.push(account_view(&state, row, &ctx).await);
    }
    Json(AccountList { accounts }).into_response()
}

/// Show an account.
#[utoipa::path(
    get,
    path = "/admin/accounts/{id}",
    operation_id = "account_show",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 200, description = "The same keys as a row of `GET /admin/accounts`, at the top level rather than nested under `accounts`.", body = Account),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 500, response = StorageFailure),
    ),
)]
async fn show_account(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    match on_store(&state, move |state| Ok(account(state, &id))).await {
        Ok(Ok(row)) => Json(account_json(&state, &row).await).into_response(),
        Ok(Err(refusal)) => refusal,
        Err(error) => store_failure(error),
    }
}

/// Pause the account.
#[utoipa::path(
    post,
    path = "/admin/accounts/{id}/pause",
    operation_id = "account_pause",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 204, description = "The account is paused."),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
async fn pause(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    set_enabled(&state, &id, false).await
}

/// Resume the account.
#[utoipa::path(
    post,
    path = "/admin/accounts/{id}/resume",
    operation_id = "account_resume",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 204, description = "The account is resumed."),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
async fn resume(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    set_enabled(&state, &id, true).await
}

/// Selection reads `enabled` off the snapshot, so a pause that is only in the store still takes traffic.
async fn set_enabled(state: &Arc<AdminState>, id: &str, enabled: bool) -> Response {
    let id = id.to_string();
    let written = on_store(state, move |state| {
        if let Err(refusal) = account(state, &id) {
            return Ok(Err(refusal));
        }
        match state.store.set_enabled(&id, enabled, accounts::ACTOR) {
            Ok(()) => Ok(Ok(state.start_reload())),
            Err(error) => Ok(Err(account_write_failure(error))),
        }
    })
    .await;
    match written {
        Ok(Ok(reload)) => reload_or_no_content(reload).await,
        Ok(Err(refusal)) => refusal,
        Err(error) => store_failure(error),
    }
}

/// Disconnect the account's credential.
#[utoipa::path(
    delete,
    path = "/admin/accounts/{id}/credentials",
    operation_id = "account_credentials_delete",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 204, description = "The credential goes, request history stays, the slot lands on `disconnected`, and an `api_key` account moves on again to `unpaired`, since it has no pairing dialog to leave `disconnected` through. A re-pair stores a fresh secret in one `PATCH /admin/accounts/{id}`."),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
// Disconnects the slot: the lifecycle bump deletes both credential kinds, and everything still holding
// the old identity's state goes with them.
async fn disconnect(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    let written = on_store(&state, move |state| {
        let row = match account(state, &id) {
            Ok(row) => row,
            Err(refusal) => return Ok(Err(refusal)),
        };
        match state.store.bump_lifecycle(&id, StateCause::Operator) {
            Ok(_) => {}
            Err(error) => return Ok(Err(account_write_failure(error))),
        }
        // The bump deleted both credential kinds, so the old identity's state goes whatever the state write below
        // answers.
        state.forget_account(&id, (state.clock)());
        // The bump leaves the slot `disconnected`, which an OAuth slot leaves again by pairing. An API-key slot
        // has no pairing to run, so it rests where a slot that never had a key rests.
        if row.kind == AccountKind::ApiKey {
            if let Err(error) =
                state
                    .store
                    .set_state(&id, AccountState::Unpaired, StateCause::Operator)
            {
                return Ok(Err(store_failure(error)));
            }
        }
        Ok(Ok(state.start_reload()))
    })
    .await;
    match written {
        Ok(Ok(reload)) => reload_or_no_content(reload).await,
        Ok(Err(refusal)) => refusal,
        Err(error) => store_failure(error),
    }
}

/// The poll's standing on an account, from the `status` the usage service holds for it, and the sentence that answers
/// while nothing composes a snapshot. The poll never asks an account without a credential, so no read is coming: the
/// card says what the operator can do, and a standing left from before the credential went would describe nothing
/// current.
fn poll_standing(
    row: &AccountRow,
    status: Option<PollStatus>,
) -> (Option<PollStatus>, &'static str) {
    if matches!(
        row.state,
        AccountState::Disconnected | AccountState::Unpaired
    ) {
        (
            None,
            "no credential is stored for this account, so pair it to load quota",
        )
    } else {
        (status, "the poll has not read this account yet")
    }
}

/// Answer the poll's latest snapshot and the poll's standing without reading the endpoint.
///
/// When the snapshot holds no windows, the windows the router holds answer in their place (persisted from the last
/// run, or read since), so `error` is set only when no windows exist at all. The windows the router holds are the last
/// reading carried forward by the router's own requests since it, so their utilization can read above that reading's
/// while `fetched_at` names the reading's instant. Before the poll first reads an account that holds none, `error`
/// reads `the poll has not read this account yet` and `fetched_at` is null. A disconnected or unpaired account, which
/// the poll never reads, answers `no credential is stored for this account, so pair it to load quota` with `poll` null
/// while the router holds no windows for it, and otherwise the windows of its last reading with `error` and `poll`
/// null. `GET /admin/accounts` carries the same `error`, `fetched_at`, `held_until` and `poll` on each `oauth` row, as
/// its `usage` block. While the account waits out a 429, `error` is the latest snapshot's (while no windows exist,
/// `usage request rate-limited` after a usage 429 and `no usage fetched yet` after a profile 429 before any reading),
/// `poll.last_error` and the `error` a refresh answers inside the hold name the endpoint and no instant, and the hold's
/// instant rides `held_until` on the usage block and `next_attempt_at` on the poll.
#[utoipa::path(
    get,
    path = "/admin/accounts/{id}/usage",
    operation_id = "account_usage",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 200, description = "The poll's latest snapshot and standing.", body = Usage),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 500, response = StorageFailure),
    ),
)]
// `GET .../usage`: the poll's latest snapshot and standing, with no read of the endpoint. A snapshot with no
// windows gives way to the windows the router holds, persisted from the last run or read since, so a card
// never reads as an error while windows exist, and the error answers only when none do.
async fn usage_latest(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    let account_id = id.clone();
    let row = match on_store(&state, move |state| Ok(account(state, &account_id))).await {
        Ok(Ok(row)) => row,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    let (poll, unread) = poll_standing(&row, state.usage.poll_status(&row.id));
    let latest = state.usage.latest_for(&row);
    let held = match &latest {
        Some(snapshot) if snapshot.has_windows() => None,
        _ => state.router.samples().await.ok().and_then(|samples| {
            samples
                .into_iter()
                .find_map(|(account_id, sample)| (account_id == id).then_some(sample))
        }),
    };
    // The usage answer carries no lead, so it reads no term for one.
    let answer = compose_usage(&id, latest, held.as_ref(), None, (state.clock)());
    Json(usage_json(
        &id,
        answer.as_ref().ok_or(unread),
        poll.as_ref(),
    ))
    .into_response()
}

/// Read the usage endpoint now.
///
/// Reads the endpoint now unless the account is backing off, through the same path as the scheduled poll: a clean
/// reading is recorded to the ledger and handed to the router, so the account's windows change on it, and the Quota
/// view's timeline when the reading's five-minute bucket holds no sample yet. The hold, the concurrency cap and the
/// coalescing bound the read, so a held-down refresh makes one request per account per fetch. A reading the poll
/// answered is followed by a read of the account's limit resets, unless that reading found the plan ended, and the
/// route waits for the read, whose failure changes nothing in the answer.
///
/// While the account's `plan_ended_at` is set, the profile is read first: a profile with a plan clears the flag and
/// the usage endpoint is read as above, and with no plan no usage request goes out and the answer is the `GET`'s,
/// `poll.last_error` reading `plan ended`.
#[utoipa::path(
    post,
    path = "/admin/accounts/{id}/usage/refresh",
    operation_id = "account_usage_refresh",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 200, description = "The same shape as `GET /admin/accounts/{id}/usage`, from the reading the poll made, its `error` set when the read failed or the account is backing off.", body = Usage),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 500, response = StorageFailure),
        (status = 503, description = "The upstream error text, once the usage service itself fails.", body = ErrorBody, example = json!({"error": "<the upstream error text>"})),
    ),
)]
// `POST .../usage/refresh`: the one manual read of the endpoint, through the poll's own path, so the reading is
// recorded to the ledger and handed to the router as a scheduled read is, and the answer is that reading, its
// error set when the read failed or the account is backing off. The hold, the concurrency cap and the coalescing
// bound it, so a held-down refresh button cannot turn into a stream of requests against a per-account rate limit.
async fn usage_refresh(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    let account_id = id.clone();
    let read = on_store(&state, move |state| {
        Ok(account(state, &account_id)
            .map(|row| (row, QuotaPoll::plan_paused(&state.store, &account_id))))
    })
    .await;
    let (row, paused) = match read {
        Ok(Ok(read)) => read,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    let poll = state.quota_poll();
    // An account whose plan ended sends no usage request until a profile read finds a plan, so the button reads the
    // profile first and, with no plan back, answers the standing as the `GET` does.
    if paused {
        poll.refresh_profile(&row).await;
        if plan_paused(&state, &id).await {
            return usage_latest(State(state), Path(id)).await;
        }
    }
    match poll.poll_account(&row).await {
        Ok(snapshot) => {
            // After the usage reading and under its hold, so the list the console loads next carries the block. The
            // service logs a failed read and the poll's method a refused one, and this answer is the usage reading's
            // either way.
            let _ = poll.read_limit_resets(&row).await;
            let poll = state.usage.poll_status(&id);
            Json(usage_json(&id, Ok(&snapshot), poll.as_ref())).into_response()
        }
        Err(error) => failure(StatusCode::SERVICE_UNAVAILABLE, &error.to_string()),
    }
}

/// Whether the account's ended plan pauses its usage reads, read on the blocking pool. A hop the runtime could not run
/// reads as not paused, as `QuotaPoll::plan_paused` reads a failed read.
async fn plan_paused(state: &Arc<AdminState>, account_id: &str) -> bool {
    let account_id = account_id.to_string();
    on_store(state, move |state| {
        Ok(QuotaPoll::plan_paused(&state.store, &account_id))
    })
    .await
    .unwrap_or(false)
}

const ACCOUNT_CHANGED: &str = "the account changed while its reset was being used";
const NOT_POLLED: &str = "the account's usage is not read, so its resets are not either";
const NOT_SUBSCRIPTION: &str = "only a subscription account holds limit resets";
const NOT_USABLE: &str = "this reset is not usable now";

/// Read an account's limit resets now.
///
/// Sends the usage read in the client's shape now, under the account's hold and the usage reads' permits, and two
/// callers at once share one request. The Quota view's dialog calls it before it opens. The answer is the account's
/// `limit_resets` member as it stands after the read: where the read failed or the hold refused it, the stored member
/// with the read's error beside it, and where the account's plan ended during the call, null with the poll's sentence
/// beside it.
#[utoipa::path(
    post,
    path = "/admin/accounts/{id}/limit-resets/read",
    operation_id = "account_limit_resets_read",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 200, description = "The account's `limit_resets` member after the read, with the read's error where it failed.", body = LimitResetsRead),
        (status = 400, description = "`only a subscription account holds limit resets`", body = ErrorBody, example = json!({"error": "only a subscription account holds limit resets"})),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        // The header goes ahead of `example`: utoipa-gen 6 takes the comma after an example as its own, so an
        // attribute after it fails to parse.
        (status = 409, description = "`the account's usage is not read, so its resets are not either`",
            headers(("x-phoebis-error-code" = String, description = "`limit_reset_not_polled`: the poll does not ask this account")),
            body = ErrorBody, example = json!({"error": "the account's usage is not read, so its resets are not either"})),
        (status = 500, response = StorageFailure),
    ),
)]
async fn limit_resets_read(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    let account_id = id.clone();
    let row = match on_store(&state, move |state| {
        Ok(limit_reset_account(state, &account_id))
    })
    .await
    {
        Ok(Ok(row)) => row,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    // A read that fails or that the hold refuses still opens the dialog, on the stored block and its age. One the
    // plan's pause refused answers no block, since the view reads none for a plan that ended.
    let error = state
        .quota_poll()
        .read_limit_resets(&row)
        .await
        .err()
        .map(|error| error.to_string());
    let uses = reset_uses_of(&state, &id).await;
    match on_store(&state, move |state| {
        current_limit_resets(state, &row, &uses)
    })
    .await
    {
        Ok(limit_resets) => Json(LimitResetsRead {
            error,
            limit_resets,
        })
        .into_response(),
        Err(error) => store_failure(error),
    }
}

/// The account's `limit_resets` member at the route's clock, from the extras read now.
fn current_limit_resets(
    state: &AdminState,
    row: &AccountRow,
    uses: &ResetUses,
) -> Result<Option<AccountLimitResets>, StoreError> {
    let extras = state.store.account_extras_of(&row.id)?.unwrap_or_default();
    Ok(limit_resets_view(
        state,
        row,
        &extras,
        uses,
        (state.clock)(),
    ))
}

/// One account's uses of a limit reset by grant id and holder, for a route that answers that account alone. A ledger
/// read that fails answers none, as the account list's falls back, so the member still goes out, with no `used_at`.
async fn reset_uses_of(state: &AdminState, account_id: &str) -> ResetUses {
    match state
        .ledger
        .db()
        .read(phoebis_ledger::limit_reset_uses)
        .await
    {
        Ok(uses) => uses_by_account(uses).remove(account_id).unwrap_or_default(),
        Err(error) => {
            tracing::warn!(account = %account_id, %error, "the limit resets' uses could not be read from the ledger");
            BTreeMap::new()
        }
    }
}

/// One account's uses of its limit resets: by grant id, then by the incarnation of the row each use was recorded
/// under, `None` for the uses recorded without one, each the newest use's instant.
type ResetUses = BTreeMap<String, BTreeMap<Option<u64>, i64>>;

/// The ledger's uses of the limit resets by account id, then by grant id and holder.
fn uses_by_account(uses: Vec<phoebis_ledger::LimitResetUsed>) -> BTreeMap<String, ResetUses> {
    let mut by_account: BTreeMap<String, ResetUses> = BTreeMap::new();
    for used in uses {
        by_account
            .entry(used.account_id)
            .or_default()
            .entry(used.grant_id)
            .or_default()
            .insert(used.incarnation, used.at);
    }
    by_account
}

/// What a use names. A member the route does not name is ignored.
#[derive(serde::Deserialize, ToSchema)]
pub(crate) struct LimitResetUseInput {
    /// The `revision` of the account's `limit_resets` member the reset was confirmed on, as the last answer carried
    /// it. A malformed value answers `400`, one the member no longer carries `409` under `limit_reset_account_changed`,
    /// and a request without it is bound to the route's own read.
    // Kept raw and apart from an absent field, as `PatchAccountInput` keeps its own, so a present null is refused with
    // its own sentence rather than read as "not sent".
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = u64)]
    pub expected_revision: Option<Value>,
}

/// Use one of an account's limit resets now.
///
/// Sends the claim the client sends for the grant, once, and answers after the reads that follow it: the usage poll's
/// own read after a reset and after an outcome the answer leaves open, and a read of the account's limit resets after
/// an open outcome, whose failure leaves the read due for the account's next poll slot. The claim runs in a task of
/// its own, so a caller that goes away cuts neither the request nor its record, and every claim that reached the
/// upstream writes one `limit_reset_claimed` row to the routing log, whatever its outcome. A refusal before the request
/// leaves sends nothing and writes no row. The body's optional `expected_revision` binds the claim to the
/// `limit_resets` member the reset was confirmed on, so a use whose account or block moved since sends nothing.
#[utoipa::path(
    post,
    path = "/admin/accounts/{id}/limit-resets/{grant}/use",
    operation_id = "account_limit_reset_use",
    tag = "Accounts",
    params(
        ("id" = String, Path, description = "The account's id"),
        ("grant" = String, Path, description = "The grant's id, as the account's `limit_resets` member lists it"),
    ),
    request_body(content = Option<LimitResetUseInput>, description = "Optional: a request with no body, or with an empty one, names no `expected_revision`", content_type = "application/json"),
    responses(
        (status = 200, description = "The claim's outcome, for a claim whose answer the router parsed, which names a `result`. An upstream 200 that names a `result` beside a member of another type is no parsed answer and reads 502 `limit_reset_unanswered`.", body = LimitResetUse),
        (status = 400, description = "- `only a subscription account holds limit resets`\n- `body must be a JSON object`\n- `expected_revision is the revision the row was read at`: a `null`, or a value that is not a non-negative integer", body = ErrorBody, example = json!({"error": "only a subscription account holds limit resets"})),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        // The header goes ahead of `example`: utoipa-gen 6 takes the comma after an example as its own, so an
        // attribute after it fails to parse.
        (status = 409, description = "- `the account changed while its reset was being used`, which carries the `limit_reset_account_changed` code\n- `a reset of this account is being used now`, which carries the `limit_reset_in_flight` code\n- `the account's identity names no organization, so pair it again`, which carries the `limit_reset_no_organization` code\n- `the account's usage is not read, so its resets are not either`, which carries the `limit_reset_not_polled` code\n- `this reset is not usable now`, which carries the `limit_reset_not_usable` code\n\nThe account changed where its row reads another holder than the row the route read, where a pairing, a disconnect or a delete crossed the claim before it left, or where the request names an `expected_revision` the account's `limit_resets` member no longer carries: the account was deleted and created again, paired again, or had a reset used since the member was read.",
            headers(("x-phoebis-error-code" = String, description = "`limit_reset_account_changed`, `limit_reset_in_flight`, `limit_reset_no_organization`, `limit_reset_not_polled` or `limit_reset_not_usable`: the refusal, with the message the bullets pair it with")),
            body = ErrorBody, example = json!({"error": "this reset is not usable now"})),
        (status = 500, response = StorageFailure),
        (status = 502, description = "- `upstream: {error}`, for a claim that never left, its token not acquired or the upstream not reached, which carries the `limit_reset_not_sent` code\n- `upstream: HTTP <status>`, for an upstream 401, 403 or 429, which carries the `limit_reset_refused` code\n- `upstream: HTTP <status>`, `upstream: <the transport's sentence>` or `upstream: no answer was read before the claim ended`, for a claim that may have left with no answer that names a `result`, which carries the `limit_reset_unanswered` code",
            headers(("x-phoebis-error-code" = String, description = "`limit_reset_not_sent`, `limit_reset_refused` or `limit_reset_unanswered`: the failure, with the message the bullets pair it with")),
            body = ErrorBody, example = json!({"error": "upstream: HTTP 500"})),
    ),
)]
async fn limit_reset_use(
    State(state): State<Arc<AdminState>>,
    Path((id, grant)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let row = match on_store(&state, move |state| Ok(limit_reset_account(state, &id))).await {
        Ok(Ok(row)) => row,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    let sent = if body.is_empty() {
        None
    } else {
        match parse_object::<LimitResetUseInput>(&body) {
            Ok(input) => input.expected_revision,
            Err(refusal) => return refusal,
        }
    };
    let expected_revision = match fence_revision(sent.as_ref()) {
        Ok(token) => token,
        Err(refusal) => return refusal,
    };
    let (answer, answered) = tokio::sync::oneshot::channel();
    // Joined here and handed to the task. A task joins nothing until it first runs, and a stop that began in
    // between would find the set empty and close the ledger under the claim.
    let first_stage = state.claims.begin();
    // A task of its own, so a console that goes away cuts neither the request nor its record. It takes the row
    // checked here, and the service claims for that row's holder alone.
    state.ledger.track(tokio::spawn(claim_and_record(
        state.clone(),
        row,
        grant,
        expected_revision,
        first_stage,
        answer,
    )));
    answered.await.unwrap_or_else(|_| {
        upstream_failure(
            "limit_reset_unanswered",
            "no answer was read before the claim ended",
        )
    })
}

/// The claim's work from the request to the answer the route waits for: the first stage (the request, the fold and
/// the event), then the reads the outcome calls for. `row` is the row the route checked, and the claim is for its
/// holder alone, and for the block `expected_revision` names where the request named one.
async fn claim_and_record(
    state: Arc<AdminState>,
    row: AccountRow,
    grant: String,
    expected_revision: Option<u64>,
    first_stage: ClaimRunning,
    answer: tokio::sync::oneshot::Sender<Response>,
) {
    let claimed = state
        .usage
        .claim_limit_reset(&row, &grant, expected_revision)
        .await;
    let poll = state.quota_poll();
    // Before the match, since a landed mark comes with a refusal, whose arm returns at once.
    poll.report_landed_mark(&row.id).await;
    let claim = match claimed {
        Ok(claim) => claim,
        Err(refusal) => {
            let _ = answer.send(refused(refusal));
            return;
        }
    };
    // A slot or a refresh can flag the plan ended while the claim is out, and such an account gets no usage request.
    // Read ahead of the event, so a reader that acts on the event finds the poll already started.
    let polls = claim.outcome != ClaimOutcome::Refused && !plan_paused(&state, &row.id).await;
    // The send that waits for room: a claim that left always leaves its row.
    let event = phoebis_ledger::limit_reset_claimed(
        &row.id,
        row.incarnation,
        accounts::ACTOR,
        &grant,
        &claim,
    );
    state.ledger.record_request(event).await;
    // A stop waits for the claim up to here. It does not wait for the reads below: they finish while the listeners'
    // drain still holds this route's answer, and the next start's poll takes what a stop cuts.
    drop(first_stage);
    if polls {
        // A joined fetch can carry a reading from before the claim, so one sent before the answer is read again. A
        // reading with an error keeps the instant of the clean one before it, so it is not asked again, and the next
        // poll slot reads the account.
        if matches!(
            poll.poll_account(&row).await,
            Ok(reading) if reading.error.is_none() && reading.fetched_at < claim.at
        ) {
            let _ = poll.poll_account(&row).await;
        }
    }
    // Only this read shows whether an open claim spent the reset, so one that failed, or that the plan's pause kept
    // back, stays due for the next slot that reads the account.
    if claim.outcome == ClaimOutcome::Unsettled
        && !read_limit_resets_after_claim(&state, &poll, &row, claim.at).await
    {
        state.usage.mark_limit_resets_due(&row);
    }
    let _ = answer.send(claim_response(&state, &row, &grant, claim).await);
}

/// Reads the account's limit resets after a claim answered at `claimed_at`, and answers whether a read landed.
async fn read_limit_resets_after_claim(
    state: &Arc<AdminState>,
    poll: &QuotaPoll,
    row: &AccountRow,
    claimed_at: i64,
) -> bool {
    if poll.read_limit_resets(row).await.is_err() {
        return false;
    }
    let account_id = row.id.clone();
    match on_store(state, move |state| {
        state.store.account_extras_of(&account_id)
    })
    .await
    {
        // A joined read can carry a block from before the attempt, which an open outcome leaves on the card as
        // usable, so a block read before the claim's answer is read once more.
        Ok(extras)
            if extras
                .as_ref()
                .and_then(|extras| extras.limit_resets_read_at)
                .is_none_or(|at| at < claimed_at) =>
        {
            poll.read_limit_resets(row).await.is_ok()
        }
        Ok(_) => true,
        Err(error) => {
            tracing::warn!(
                account = %row.id,
                %error,
                "the instant of the limit resets read after a claim could not be read"
            );
            true
        }
    }
}

/// The answer to a claim the service refused before its request left. The match has no catch-all arm, so a refusal
/// the service gains does not compile without its answer.
fn refused(refusal: ClaimRefusal) -> Response {
    match refusal {
        ClaimRefusal::AccountChanged => failure_with_code(
            StatusCode::CONFLICT,
            "limit_reset_account_changed",
            ACCOUNT_CHANGED,
        ),
        ClaimRefusal::InFlight => failure_with_code(
            StatusCode::CONFLICT,
            "limit_reset_in_flight",
            "a reset of this account is being used now",
        ),
        ClaimRefusal::NoOrganization => failure_with_code(
            StatusCode::CONFLICT,
            "limit_reset_no_organization",
            "the account's identity names no organization, so pair it again",
        ),
        ClaimRefusal::NotSent(detail) => upstream_failure("limit_reset_not_sent", &detail),
        ClaimRefusal::NotUsable => {
            failure_with_code(StatusCode::CONFLICT, "limit_reset_not_usable", NOT_USABLE)
        }
    }
}

/// A claim's 502 under `code`, with the upstream's detail as its message.
fn upstream_failure(code: &'static str, detail: &str) -> Response {
    failure_with_code(
        StatusCode::BAD_GATEWAY,
        code,
        &format!("upstream: {detail}"),
    )
}

/// The route's answer to a claim that left: 200 for a parsed answer, with the account's member read now, and a 502
/// otherwise, its code from the claim's outcome and its words from the status or the error. Nothing read here after
/// the request left turns the outcome into another answer.
async fn claim_response(
    state: &Arc<AdminState>,
    row: &AccountRow,
    grant: &str,
    claim: Claim,
) -> Response {
    let ClaimReply::Answered {
        answer: Some(answer),
        ..
    } = claim.reply
    else {
        // By the status where a head arrived, so a 200 the router cannot parse reads `HTTP 200`.
        let detail = match claim.reply {
            ClaimReply::Answered { status, .. } => format!("HTTP {status}"),
            ClaimReply::Failed(error) => error,
        };
        // Every reader of a claim takes its class from the service's outcome, so no status rule is repeated here.
        return match claim.outcome {
            ClaimOutcome::Refused => upstream_failure("limit_reset_refused", &detail),
            ClaimOutcome::Unsettled | ClaimOutcome::Used => {
                upstream_failure("limit_reset_unanswered", &detail)
            }
        };
    };
    let mut uses = reset_uses_of(state, &row.id).await;
    // The claim's event is handed to the ledger's writer before this answer and may not be written yet.
    if claim.outcome == ClaimOutcome::Used {
        let at = uses
            .entry(grant.to_string())
            .or_default()
            .entry(Some(row.incarnation))
            .or_insert(claim.at);
        *at = (*at).max(claim.at);
    }
    let read_row = row.clone();
    let limit_resets = on_store(state, move |state| {
        current_limit_resets(state, &read_row, &uses)
    })
    .await
    .unwrap_or_else(|error| {
        tracing::warn!(
            account = %row.id,
            %error,
            "the answer to a limit reset claim could not read the account's block"
        );
        None
    });
    Json(LimitResetUse {
        cleared: answer.cleared,
        cooldown_until: answer.cooldown_until,
        limit_resets,
        outcome: claim.outcome.as_str().into(),
        reason: answer.reason,
        resets_left: answer.resets_left,
        result: answer.result,
        weekly_resets_at: answer.weekly_resets_at,
    })
    .into_response()
}

/// Verify an API key.
#[utoipa::path(
    post,
    path = "/admin/accounts/{id}/verify",
    operation_id = "account_verify",
    tag = "Accounts",
    params(("id" = String, Path, description = "The account's id")),
    responses(
        (status = 200, description = "The key check's result.", body = Verify),
        (status = 400, description = "`only an API-key account is verified this way`", body = ErrorBody, example = json!({"error": "only an API-key account is verified this way"})),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 409, description = "`account holds no API key`", body = ErrorBody, example = json!({"error": "account holds no API key"})),
        (status = 500, response = StorageFailure),
        (status = 502, description = "`upstream: {error}`", body = ErrorBody, example = json!({"error": "upstream: {error}"})),
    ),
)]
// Answers whether an API key still works, by asking the cheapest authenticated endpoint there is: the
// catalog discovery, which goes to the account's own host over the pool that host belongs to.
async fn verify(State(state): State<Arc<AdminState>>, Path(id): Path<String>) -> Response {
    let row = match on_store(&state, move |state| Ok(account(state, &id))).await {
        Ok(Ok(row)) => row,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    if row.kind != AccountKind::ApiKey {
        return failure(
            StatusCode::BAD_REQUEST,
            "only an API-key account is verified this way",
        );
    }
    let (ok, status) = match state.catalog.discover(&row).await {
        Ok(_) => (true, 200),
        Err(DiscoveryError::Unauthorized) => (false, 401),
        Err(DiscoveryError::Status(status)) => (false, status),
        Err(DiscoveryError::NoCredential) => {
            return failure(StatusCode::CONFLICT, "account holds no API key")
        }
        Err(error) => return failure(StatusCode::BAD_GATEWAY, &format!("upstream: {error}")),
    };
    Json(Verify { ok, status }).into_response()
}

/// Exactly one of `account_id` or `new`, and the login kind.
#[derive(serde::Deserialize, ToSchema)]
pub(crate) struct PairingStartInput {
    /// An existing OAuth account: its first pairing, or a re-pair after Disconnect or a credential failure.
    #[serde(default)]
    pub account_id: Option<String>,
    /// `claude_ai`, the default, or `console`.
    #[serde(default)]
    #[schema(example = "claude_ai")]
    pub login: Option<String>,
    /// The router reserves the id for the session and writes the row at the confirm, so a session that is
    /// canceled, expires or fails leaves no account.
    #[serde(default, rename = "new")]
    pub new_account: Option<NewAccountInput>,
}

/// An account that does not exist yet.
#[derive(serde::Deserialize, ToSchema)]
pub(crate) struct NewAccountInput {
    /// `[a-z0-9][a-z0-9-]{0,63}`.
    pub id: String,
    /// At most 256 bytes.
    pub label: String,
}

/// Either `url` alone, or `code` and `state` together.
#[derive(serde::Deserialize, ToSchema)]
pub(crate) struct PairingCallbackInput {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
    /// The whole callback URL the browser landed on.
    #[serde(default)]
    pub url: Option<String>,
}

/// The pairing session the browser is sent to.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairingStarted {
    pub id: String,
    pub authorization_url: String,
    pub redirect_uri: String,
    pub expires_at: i64,
}

/// A pairing session as its owner reads it.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairingSessionView {
    /// The reserved id for a session started with `new`.
    pub account_id: String,
    pub expires_at: i64,
    pub id: String,
    /// One of eight values: `canceled`, `code_received`, `confirmed`, `confirming`, `exchanged`, `expired`,
    /// `failed`, `pending`.
    #[schema(example = "canceled")]
    pub status: String,
}

/// The exchange's result, once the token exchange and profile lookup succeed.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Exchanged {
    /// `exchanged`.
    #[schema(example = "exchanged")]
    pub status: String,
    pub pending: PendingIdentityView,
}

/// The identity the exchange answered, which the confirm commits.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingIdentityView {
    pub account_uuid: String,
    pub email: String,
    pub organization_name: Option<String>,
    pub organization_uuid: Option<String>,
}

/// The committed pairing.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Confirmed {
    pub account_id: String,
    /// `confirmed`.
    #[schema(example = "confirmed")]
    pub status: String,
    /// The first usage poll runs in the background, so the account's windows land a few seconds after this
    /// answer. False for an account whose plan-ended flag stands, which no usage poll reads.
    pub first_poll_in_flight: bool,
}

/// Start a pairing session.
#[utoipa::path(
    post,
    path = "/admin/oauth/sessions",
    operation_id = "pairing_start",
    tag = "Pairing",
    request_body(content = PairingStartInput, content_type = "application/json"),
    responses(
        (status = 201, description = "The started session.", body = PairingStarted),
        (status = 400, description = "- `a new account needs a label`\n- `body must carry an account_id or a new account`\n- `id must match [a-z0-9][a-z0-9-]{0,63}`\n- `label is at most 256 bytes`\n- `login must be claude_ai or console`\n- `only an OAuth account is paired this way`", body = ErrorBody, example = json!({"error": "a new account needs a label"})),
        (status = 404, description = "`account not found`", body = ErrorBody, example = json!({"error": "account not found"})),
        (status = 409, description = "- `a pairing session is already in progress for this account`: another admin session's pairing stands, or the account's pairing is being confirmed. A start by the admin session that owns the standing pairing replaces it, and the old link stops working.\n- `an account with this id exists`", body = ErrorBody, example = json!({"error": "a pairing session is already in progress for this account"})),
        (status = 500, response = StorageFailure),
    ),
)]
async fn pairing_start(
    State(state): State<Arc<AdminState>>,
    Extension(caller): Extension<Caller>,
    body: Bytes,
) -> Response {
    let malformed = || {
        failure(
            StatusCode::BAD_REQUEST,
            "body must carry an account_id or a new account",
        )
    };
    let Ok(input) = serde_json::from_slice::<PairingStartInput>(&body) else {
        return malformed();
    };
    let (account_id, new_account) = match (input.account_id, input.new_account) {
        (Some(account_id), None) => (account_id, None),
        (None, Some(new_account)) => (new_account.id.clone(), Some(new_account)),
        _ => return malformed(),
    };
    let kind = match input.login.as_deref() {
        None | Some("claude_ai") => LoginKind::ClaudeAi,
        Some("console") => LoginKind::Console,
        Some(_) => {
            return failure(
                StatusCode::BAD_REQUEST,
                "login must be claude_ai or console",
            )
        }
    };
    // The lifecycle the pairing starts from, and the row a start with `new` leaves for the confirm to write.
    let (lifecycle_generation, new_account) = match new_account {
        None => {
            let read = account_id.clone();
            let row = match on_store(&state, move |state| Ok(account(state, &read))).await {
                Ok(Ok(row)) => row,
                Ok(Err(refusal)) => return refusal,
                Err(error) => return store_failure(error),
            };
            // An API-key slot has no login to run: committing an OAuth bundle onto it would leave a credential
            // the relay never reaches for, since it picks the credential by the account's kind.
            if row.kind != AccountKind::Oauth {
                return failure(
                    StatusCode::BAD_REQUEST,
                    "only an OAuth account is paired this way",
                );
            }
            (row.lifecycle_generation, None)
        }
        Some(new_account) => {
            if let Err(refusal) = accounts::check_slug(&new_account.id) {
                return refusal;
            }
            if let Err(refusal) = accounts::within_text_bound("label", Some(&new_account.label)) {
                return refusal;
            }
            let label = new_account.label.trim().to_string();
            if label.is_empty() {
                return failure(StatusCode::BAD_REQUEST, "a new account needs a label");
            }
            // No row is written until the confirm, so a held id is refused here. A create that lands in between
            // meets the store's constraint at the confirm instead.
            let read = new_account.id.clone();
            match on_store(&state, move |state| state.store.account(&read)).await {
                Ok(None) => {}
                Ok(Some(_)) => return failure(StatusCode::CONFLICT, accounts::DUPLICATE_ID),
                Err(error) => return store_failure(error),
            }
            // A row born at the confirm starts its lifecycle at 1, as a created row does.
            (
                1,
                Some(NewAccount {
                    id: new_account.id,
                    label,
                }),
            )
        }
    };
    // The provider knows two redirects for this client: a loopback URL on an OS-assigned port, and a page on
    // platform.claude.com that shows the code. The loopback one keeps the browser off the provider's page: the
    // navigation to localhost fails to load and the operator pastes the URL from the address bar, or the code.
    let redirect_uri = loopback_redirect_uri(ephemeral_port());
    let now = (state.clock)();
    let Started {
        session,
        superseded,
    } = match state
        .pairing
        .start(&account_id, &caller.session_id, &redirect_uri, now)
    {
        Ok(started) => started,
        Err(error) => return pairing_failure(error),
    };
    // The replaced pairing can never be confirmed, so its bundle leaves memory now rather than at the sweep.
    if let Some(id) = superseded {
        state.vault.discard(&id, now);
    }
    state.vault.open(
        &session.id,
        &account_id,
        &caller.session_id,
        lifecycle_generation,
        session.deadline,
        new_account,
    );
    let url = authorization_url(
        state.profile,
        kind,
        &redirect_uri,
        state.profile.control.default_login_scopes,
        &session.pkce.challenge,
        &session.state,
    );
    let mut response = (
        StatusCode::CREATED,
        Json(PairingStarted {
            id: session.id.clone(),
            authorization_url: url,
            redirect_uri,
            expires_at: session.deadline,
        }),
    )
        .into_response();
    response
        .extensions_mut()
        .insert(CreatedId(session.id.clone()));
    response
}

/// Read a pairing session.
#[utoipa::path(
    get,
    path = "/admin/oauth/sessions/{id}",
    operation_id = "pairing_show",
    tag = "Pairing",
    params(("id" = String, Path, description = "The pairing session's id")),
    responses(
        (status = 200, description = "The session and its status.", body = PairingSessionView),
        (status = 404, description = "`pairing session not found`, including for a session id that exists but belongs to a different caller's session: an unguessable handle answers the same as one that never existed.", body = ErrorBody, example = json!({"error": "pairing session not found"})),
    ),
)]
async fn pairing_show(
    State(state): State<Arc<AdminState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Response {
    let Some(session) = state.pairing.get(&id, &caller.session_id, (state.clock)()) else {
        return failure(StatusCode::NOT_FOUND, "pairing session not found");
    };
    let status = reported_status(&session).to_string();
    Json(PairingSessionView {
        account_id: session.account_id,
        expires_at: session.deadline,
        id: session.id,
        status,
    })
    .into_response()
}

/// Cancel a pairing session.
#[utoipa::path(
    delete,
    path = "/admin/oauth/sessions/{id}",
    operation_id = "pairing_cancel",
    tag = "Pairing",
    params(("id" = String, Path, description = "The pairing session's id")),
    responses(
        (status = 204, description = "The session is canceled."),
        (status = 404, description = "`pairing session not found`", body = ErrorBody, example = json!({"error": "pairing session not found"})),
        (status = 409, description = "- `pairing session expired`\n- `pairing session already consumed`", body = ErrorBody, example = json!({"error": "pairing session expired"})),
    ),
)]
async fn pairing_cancel(
    State(state): State<Arc<AdminState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Response {
    let now = (state.clock)();
    match state.pairing.cancel(&id, &caller.session_id, now) {
        Ok(()) => {
            state.vault.discard(&id, now);
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => pairing_failure(error),
    }
}

/// Deliver the upstream's callback.
#[utoipa::path(
    post,
    path = "/admin/oauth/sessions/{id}/callback",
    operation_id = "pairing_callback",
    tag = "Pairing",
    params(("id" = String, Path, description = "The pairing session's id")),
    request_body(content = PairingCallbackInput, content_type = "application/json"),
    responses(
        (status = 200, description = "The identity the upstream answered.", body = Exchanged),
        (status = 400, description = "- `body must carry the callback url, or a code and a state`\n- `callback does not match the registered redirect`\n- `invalid callback: <detail>`\n- `state does not match the pairing session`", body = ErrorBody, example = json!({"error": "body must carry the callback url, or a code and a state"})),
        (status = 404, description = "`pairing session not found`", body = ErrorBody, example = json!({"error": "pairing session not found"})),
        (status = 409, description = "- `pairing session expired`\n- `pairing session already consumed`\n- `pairing session did not accept the callback`\n- `the pairing session was closed while the code was being exchanged`", body = ErrorBody, example = json!({"error": "pairing session expired"})),
        (status = 502, description = "The upstream's detail, never the token itself, when the exchange is rejected.", body = ErrorBody, example = json!({"error": "<the upstream's detail>"})),
    ),
)]
async fn pairing_callback(
    State(state): State<Arc<AdminState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let now = (state.clock)();
    let malformed = || {
        failure(
            StatusCode::BAD_REQUEST,
            "body must carry the callback url, or a code and a state",
        )
    };
    let Ok(input) = serde_json::from_slice::<PairingCallbackInput>(&body) else {
        return malformed();
    };
    let callback = match (input.url, input.code, input.state) {
        (Some(url), _, _) => CallbackInput::Url(url),
        (None, Some(code), Some(state)) => CallbackInput::Code { code, state },
        _ => return malformed(),
    };
    let session = match state
        .pairing
        .accept_callback(&id, &caller.session_id, callback, now)
    {
        Ok(session) => session,
        Err(error) => return pairing_failure(error),
    };
    let PairingStatus::CodeReceived { code } = &session.status else {
        return failure(
            StatusCode::CONFLICT,
            "pairing session did not accept the callback",
        );
    };
    let exchanged = exchange(&state, &session, code).await;
    // The exchange is a call to the upstream, so what follows it is dated by a clock read behind it.
    let now = (state.clock)();
    let (identity, bundle, profile) = match exchanged {
        Ok(exchanged) => exchanged,
        // The authorization code is spent whether or not the exchange worked, so a rejected one ends the
        // session rather than leaving it in flight: the account would otherwise stay busy for the rest of
        // the ten-minute deadline with nothing able to finish it. The operator is told the upstream's detail.
        // The session records the same words unless a cancel or the pairing's deadline ended it while the
        // exchange ran, and such a session keeps that end.
        Err(detail) => {
            state.vault.discard(&id, now);
            let _ = state.pairing.fail(&id, &caller.session_id, &detail, now);
            return failure(StatusCode::BAD_GATEWAY, &detail);
        }
    };
    // The pairing session moves first: it is what the confirmation is checked against, so a bundle must
    // never sit in the vault for a session that says it is anything but exchanged.
    if let Err(error) = state
        .pairing
        .mark_exchanged(&id, &caller.session_id, identity.clone(), now)
    {
        state.vault.discard(&id, now);
        return pairing_failure(error);
    }
    if !state
        .vault
        .record_exchange(&id, identity.clone(), bundle, profile)
    {
        return failure(
            StatusCode::CONFLICT,
            "the pairing session was closed while the code was being exchanged",
        );
    }
    Json(Exchanged {
        status: "exchanged".into(),
        pending: PendingIdentityView {
            account_uuid: identity.account_uuid,
            email: identity.email,
            organization_name: identity.organization_name,
            organization_uuid: identity.organization_uuid,
        },
    })
    .into_response()
}

/// Confirm the pairing into a credential.
///
/// The answer comes once the account's credential is committed, its state set to `ready`, its usage cache
/// invalidated, and its cached catalog evicted, fetched again on the next read. The answer does not wait for the usage
/// endpoint: the confirm reads it right after answering, records the first sample and hands it to the router, so the
/// account's windows show within seconds. An account whose plan-ended flag stands, kept by a profile that still
/// reports no plan, takes no such read, as the usage poll reads no such account. For a session started with `new`, the
/// account row is created `ready` with its identity, its credential and its profile in one write, and the mutation log
/// names the created account.
#[utoipa::path(
    post,
    path = "/admin/oauth/sessions/{id}/confirm",
    operation_id = "pairing_confirm",
    tag = "Pairing",
    params(("id" = String, Path, description = "The pairing session's id")),
    responses(
        (status = 200, description = "The account, the confirmed status, and `first_poll_in_flight`, true when the confirm started the account's first usage poll.", body = Confirmed),
        (status = 404, description = "- `pairing session not found`\n- `account not found`", body = ErrorBody, example = json!({"error": "pairing session not found"})),
        // The header goes ahead of `example`: utoipa-gen 6 takes the comma after an example as its own, so an
        // attribute after it fails to parse.
        (status = 409, description = "- `pairing session expired`\n- `pairing session already consumed`\n- `pairing session has no exchanged credential`\n- `the account was disconnected while pairing`\n- `the credential changed while pairing, so start the pairing again`\n- `{label} holds a credential sealed under another storage key, so disconnect it before pairing again`, which carries the `sealed_under_another_key` code\n- `this slot is already paired to a different upstream account`\n- `that upstream account is already paired to another slot`\n- `an account with this id exists`",
            headers(("x-phoebis-error-code" = String, description = "`sealed_under_another_key`: the slot's stored credential does not open under this router's storage key")),
            body = ErrorBody, example = json!({"error": "pairing session expired"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
// Commits a pairing. An existing row passes four checks that all have to hold at once. A row the start
// reserved with `new` is written by the one create, which the store refuses when another slot holds the
// identity or a create took the id meanwhile. Every one of them refuses rather than repairs, and every
// refusal drops the pending bundle, so no path through here leaves a credential behind that a later call
// could commit.
async fn pairing_confirm(
    State(state): State<Arc<AdminState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<String>,
) -> Response {
    let now = (state.clock)();
    // Claiming the session is the first thing this does, and it is what makes everything below safe: the
    // status moves out of `Exchanged` under the sessions lock, so a cancellation arriving while the
    // credential is being installed is refused rather than leaving the account paired behind it. An expired
    // session, one that never reached an exchange, and one somebody else owns are all refused here too.
    if let Err(error) = state.pairing.claim_confirm(&id, &caller.session_id, now) {
        // A claim that does not land leaves the session and the vault exactly as they were. The refusal may
        // well be about a session another confirmation is holding at this moment, and emptying the vault from
        // here would fail that one too; the rest name a session this caller does not own, or one that is
        // still usable. A session that ran out of time is the exception: it can never be confirmed, and its
        // authorization code is spent, so the credential waiting on it is dropped now rather than held until
        // the process restarts.
        if matches!(error, PairingError::Expired) {
            state.vault.discard(&id, now);
        }
        return pairing_failure(error);
    }
    // Kept for the answer to a hop the runtime could not run, which answers as a failed write of the closure does.
    let (session, owner) = (id.clone(), caller.session_id.clone());
    // One call from the vault's take to the reload's request, so a client that leaves during the hop cuts neither a
    // step behind a write nor a refusal's drop of the pending bundle.
    let confirmed = on_store(&state, move |state| {
        let conflict = |state: &AdminState, message: &'static str| {
            let _ = state.pairing.fail(&id, &caller.session_id, message, now);
            state.vault.discard(&id, now);
            failure(StatusCode::CONFLICT, message)
        };
        let unstored = |state: &AdminState, error: StoreError| {
            let _ = state
                .pairing
                .fail(&id, &caller.session_id, "storage failure", now);
            state.vault.discard(&id, now);
            store_failure(error)
        };
        // AES-GCM cannot tell a blob sealed under another storage key from a damaged one, so both answer this, and
        // the operator's way out of either is Disconnect, which deletes the blob.
        let sealed = |state: &AdminState, label: &str| {
            let message = format!(
                "{label} holds a credential sealed under another storage key, so disconnect it before pairing again"
            );
            let _ = state.pairing.fail(&id, &caller.session_id, &message, now);
            state.vault.discard(&id, now);
            failure_with_code(StatusCode::CONFLICT, "sealed_under_another_key", &message)
        };

        let Some(pending) = state.vault.take_exchange(&id, now) else {
            return Ok(Err(conflict(
                state,
                "pairing session has no exchanged credential",
            )));
        };
        let identity = Identity {
            account_uuid: pending.identity.account_uuid.clone(),
            email: pending.identity.email.clone(),
            organization_uuid: pending.identity.organization_uuid.clone(),
        };
        let (row, created) = match pending.new_account {
            Some(new_account) => {
                let row = AccountRow {
                    id: new_account.id,
                    kind: AccountKind::Oauth,
                    label: new_account.label,
                    enabled: true,
                    identity: Some(identity),
                    lifecycle_generation: 1,
                    incarnation: 1,
                    revision: 1,
                    state: AccountState::Ready,
                    state_cause: StateCause::Paired,
                };
                // One transaction for the row, its identity, its credential and its profile: a confirm that cannot
                // write the row stores no credential, and one that cannot write the credential leaves no row.
                if let Err(error) = state.store.create_paired_account(
                    &row,
                    &pending.bundle,
                    &pending.profile.raw.to_string(),
                    &pending.profile.subscription,
                    now,
                    accounts::ACTOR,
                ) {
                    return Ok(Err(match error {
                        StoreError::IdentityTaken => conflict(
                            state,
                            "that upstream account is already paired to another slot",
                        ),
                        // The start's read found no row and a create landed since, so the row standing under the
                        // id belongs to that create, untouched and without a credential.
                        StoreError::IdTaken(_) => conflict(state, accounts::DUPLICATE_ID),
                        other => unstored(state, other),
                    }));
                }
                (row, true)
            }
            None => {
                let row = match account(state, &pending.account_id) {
                    Ok(row) => row,
                    Err(refusal) => {
                        let _ = state.pairing.fail(
                            &id,
                            &caller.session_id,
                            "account unavailable",
                            now,
                        );
                        return Ok(Err(refusal));
                    }
                };
                // The binding to the upstream account is permanent: `bump_lifecycle` clears credentials but never
                // the binding, so a slot stays with the upstream account it was first paired to, and its
                // organization follows the upstream's answers. Moving a slot elsewhere means deleting it.
                if row
                    .identity
                    .as_ref()
                    .is_some_and(|bound| bound.account_uuid != pending.identity.account_uuid)
                {
                    return Ok(Err(conflict(
                        state,
                        "this slot is already paired to a different upstream account",
                    )));
                }
                if row.identity.is_none() {
                    // The store's unique index over the bound account uuid is what refuses the second slot. A scan
                    // here would have to read every row and could still lose to a confirmation landing between the
                    // read and the write.
                    match state.store.set_identity(&row.id, &identity) {
                        Ok(()) => {}
                        Err(StoreError::IdentityTaken) => {
                            return Ok(Err(conflict(
                                state,
                                "that upstream account is already paired to another slot",
                            )))
                        }
                        Err(error) => return Ok(Err(unstored(state, error))),
                    }
                }
                let expected = match state.store.credentials(&row.id) {
                    Ok(current) => current.map(|bundle| bundle.generation),
                    Err(StoreError::Crypto) => return Ok(Err(sealed(state, &row.label))),
                    Err(error) => return Ok(Err(unstored(state, error))),
                };
                // The lifecycle carried from the exchange, not `row`'s own read: the store's fence is the one that
                // counts, and it has to be checked against what the pairing started from, not against a read this
                // same request just took, or a disconnect that landed before this call would pass its own fresh
                // state back to itself.
                if let Err(error) = state.store.commit_pairing(
                    &row.id,
                    row.incarnation,
                    pending.lifecycle_generation,
                    expected,
                    &pending.bundle,
                ) {
                    return Ok(Err(match error {
                        StoreError::Disconnected => {
                            conflict(state, "the account was disconnected while pairing")
                        }
                        StoreError::Stale => conflict(
                            state,
                            "the credential changed while pairing, so start the pairing again",
                        ),
                        // A bundle without a refresh token opens the row it replaces to carry that token forward.
                        StoreError::Crypto => sealed(state, &row.label),
                        other => unstored(state, other),
                    }));
                }
                (row, false)
            }
        };
        // Dropped at the commit, so a refusal past it leaves no cache serving the replaced bundle.
        state.drop_credential_caches(&row.id);
        // A row born paired took its profile and state in the create's transaction.
        if !created {
            // Stored now rather than left to the poll, so a freshly paired account shows its plan and start at
            // once instead of waiting out the next interval. A failure here is not the confirm's to fail, since the
            // poll rewrites the row regardless.
            if let Err(error) = state.store.set_profile(
                &row.id,
                &pending.profile.raw.to_string(),
                &pending.profile.subscription,
            ) {
                tracing::warn!(account = %row.id, %error, "the profile could not be stored after pairing");
            }
            if let Err(error) =
                state
                    .store
                    .set_state(&row.id, AccountState::Ready, StateCause::Paired)
            {
                return Ok(Err(unstored(state, error)));
            }
        }
        // The confirmed pairing names the plan its profile holds, so a flag an ended plan left goes with it, published
        // by the reload below. A profile that still reports no plan keeps the flag, as the poll would set it again.
        if !created && !phoebis_store::reports_no_plan(&pending.profile.raw) {
            match state.store.clear_plan_ended(&row.id) {
                Ok(true) => state.ledger.record(phoebis_ledger::plan_restored(
                    &row.id,
                    now,
                    "pairing",
                    &pending.profile.raw,
                )),
                Ok(false) => {}
                Err(error) => return Ok(Err(unstored(state, error))),
            }
        }
        // The pairing is over, so the account's one-at-a-time slot is handed back. The credential is already
        // committed at this point, so a session that refuses to close costs the account nothing beyond the
        // wait for its own deadline.
        if let Err(error) = state.pairing.confirm(&id, &caller.session_id, now) {
            tracing::warn!(%error, "a confirmed pairing session could not be closed");
        }
        Ok(Ok((row, created, state.start_reload())))
    })
    .await;
    let (row, created, reload) = match confirmed {
        Ok(Ok(confirmed)) => confirmed,
        Ok(Err(refusal)) => return refusal,
        Err(error) => {
            let _ = state.pairing.fail(&session, &owner, "storage failure", now);
            state.vault.discard(&session, now);
            return store_failure(error);
        }
    };
    let mut response = match reload_or_refuse(reload).await {
        Err(refusal) => refusal,
        Ok(()) => {
            // The first reading is taken now rather than left to the scheduler's next pass, so the account's
            // windows show as soon as the endpoint answers. The answer does not wait on it: the endpoint can be
            // slow and the pairing is committed either way, so a failed read records no reading, and the account's slot
            // tries again unless the failure sent the account to re-pair. Tracked so a shutdown aborts a read still in
            // flight rather than letting it record into the closing channel. A flag the confirm kept pauses the
            // account's usage reads as it pauses the poll's schedule: a reading would land after the flag and take the
            // term-ended row's pair with it.
            let first_poll = !plan_paused(&state, &row.id).await;
            if first_poll {
                let polled = Arc::clone(&state);
                let account_id = row.id.clone();
                let handle = tokio::spawn(async move {
                    let read = account_id.clone();
                    match on_store(&polled, move |state| state.store.account(&read)).await {
                        Ok(Some(committed)) => {
                            polled
                                .quota_poll()
                                .read_in_slot_order(&committed, false)
                                .await;
                        }
                        Ok(None) => {
                            tracing::debug!(account = %account_id, "the account was deleted before its first poll")
                        }
                        Err(error) => {
                            tracing::debug!(account = %account_id, %error, "the account could not be re-read for its first poll")
                        }
                    }
                });
                state.ledger.track(handle);
            }
            Json(Confirmed {
                account_id: row.id.clone(),
                status: "confirmed".into(),
                first_poll_in_flight: first_poll,
            })
            .into_response()
        }
    };
    if created {
        // The row exists from here on, so every answer, a reload refusal included, names it to the mutation log.
        response
            .extensions_mut()
            .insert(LoggedEntity("account", row.id));
    }
    response
}

/// The process's standing: the version, the readiness, the ledger's and the router's counters, the bus, the
/// pricing sources, the recent gaps, the cache warming and the session engine.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct System {
    pub version: String,
    /// The full commit the router was built from, or `unknown` for a build that had none, as every answer carries it
    /// in `x-phoebis-build`.
    pub build: String,
    pub profile: String,
    pub uptime_seconds: i64,
    pub storage_ok: bool,
    pub ready: bool,
    /// The components that died: `ledger`, `router`, `store`.
    pub dead: Vec<String>,
    pub ledger: LedgerStats,
    pub router: RouterStats,
    /// Per subscriber.
    pub bus: Vec<BusSubscriber>,
    /// The requests whose usage the price table could not price, counted once per request since start.
    pub pricing_unknown_models: u64,
    pub pricing: PricingSources,
    /// Recent `ledger_gap` events.
    pub gaps: Vec<crate::requests::Event>,
    pub keepalive: KeepaliveStats,
    pub sessions: SessionsStats,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LedgerStats {
    pub schema_version: Option<u32>,
    pub written: u64,
    pub dropped: u64,
    /// The batches lost since start because the write panicked, their records counted in `dropped`.
    pub write_failures: u64,
    /// The tries the ledger file refused since start.
    pub write_retries: u64,
    /// The cache-map writes whose decision row the ledger never stored, counted and never retried.
    pub cache_map_orphans: u64,
    /// The router events the ledger's mirror missed because its receiver lagged, each a decision or an event row
    /// never written.
    pub mirror_lagged: u64,
    pub gaps: u64,
    /// The instant of the writer's newest gap of dropped records, null while it has recorded none since the start.
    pub last_gap_at: Option<i64>,
    pub channel_depth: usize,
    /// The records waiting in the writer channel now.
    pub queued: usize,
    /// Whether admission refuses with `ledger_behind` (from 2,048 queued).
    pub behind: bool,
    /// The requests answered `ledger_behind`.
    pub behind_refusals: u64,
    /// Whether a batch failed to land and the spend has not been read again since.
    pub degraded: bool,
    /// 1 while a batch is under retry.
    pub retrying: u64,
    /// The priced records parked in the ledger file.
    pub parked_priced: u64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RouterStats {
    /// The queue's size.
    pub command_depth: usize,
    /// The commands waiting in it now.
    pub queued: usize,
    /// The reports a closed queue refused at shutdown, per kind, with a member for every kind of the routing crate's
    /// `Report::KINDS`.
    #[schema(value_type = BTreeMap<String, u64>)]
    pub dropped_reports: indexmap::IndexMap<String, u64>,
    /// The refusal records a full or closed router queue refused, each a decision row never written.
    pub dropped_refusals: u64,
    /// The routing state writer.
    pub writer: WriterStats,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WriterStats {
    /// The batches waiting in its channel.
    pub depth: usize,
    /// The writes held in memory past its bound of 1,024 batches, one per row.
    pub deferred: usize,
    /// Whether writes are held in memory.
    pub degraded: bool,
    /// The batches the registry file as a whole refused since start.
    pub failed_batches: u64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BusSubscriber {
    pub subscriber: String,
    pub dropped: u64,
    pub panics: u64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PricingSources {
    pub api_prices: PricingSource,
    pub subscription_costs: PricingSource,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PricingSource {
    /// The configured path or null when the key is unset.
    pub path: Option<String>,
    /// `shipped`, or `file` when that path was read.
    #[schema(example = "shipped")]
    pub source: String,
    /// The `effective` of the revision in force as its file wrote it, a date `YYYY-MM-DD` or an instant
    /// `YYYY-MM-DDTHH:MM:SSZ`.
    pub effective: String,
    /// How many revisions the file lists.
    pub revisions: usize,
    /// The `effective` of the first revision that takes effect after the one in force, as its file wrote it, null
    /// when none is.
    pub next: Option<String>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeepaliveStats {
    pub bus_gaps: u64,
    pub retained_bytes: usize,
    pub running_probes: usize,
}

/// The session engine's counts.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionsStats {
    /// The agent records that hold a slot under `sessions.max_agents`.
    pub agents: usize,
    /// Every session entry the session engine holds, an ended session's among them until its expiry or until a
    /// registration of its key removes it.
    pub entries: usize,
    /// The sessions that hold a slot under `sessions.max_sessions`, the count the keepalive overview answers beside
    /// the cap.
    pub live: usize,
}

/// Read the process's standing.
#[utoipa::path(
    get,
    path = "/admin/system",
    operation_id = "system_show",
    tag = "System",
    responses(
        (status = 200, description = "The standing.", body = System),
    ),
)]
async fn system(State(state): State<Arc<AdminState>>) -> Response {
    let now = (state.clock)();
    let uptime = (now - state.started_at).max(0) / 1_000;
    let stats = state.ledger.stats();
    let load = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
    let read = state
        .ledger
        .db()
        .read(move |c| phoebis_ledger::recent_gaps(c, now - phoebis_routing::DAY_MS, 50))
        .await;
    let gaps = match read {
        Ok(gaps) => gaps,
        // The gap counter in the same response is whatever the writer reached, so an empty list from a read
        // that failed would tell the operator the counter has nothing behind it.
        Err(error) => {
            tracing::warn!(%error, "the ledger's gap events could not be read");
            Vec::new()
        }
    };
    let parked = match state.ledger.db().read(phoebis_ledger::parked_count).await {
        Ok(parked) => parked,
        Err(error) => {
            tracing::warn!(%error, "the ledger's parked records could not be counted");
            0
        }
    };
    let keepalive_stats = state.engine.stats();
    let writer = state.router.writer_status();
    // A hop the runtime could not run reads as a failed read of the store.
    let dead = on_store(&state, |state| Ok(state.readiness.dead()))
        .await
        .unwrap_or_else(|_| {
            readiness::dead_of(
                state.readiness.ledger.is_alive(),
                state.readiness.router.is_alive(),
                false,
            )
        });
    let dropped_reports = state
        .router
        .dropped_reports()
        .into_iter()
        .map(|(kind, n)| (kind.to_string(), n))
        .collect::<indexmap::IndexMap<String, u64>>();
    let revisions = state.pricing.revisions();
    let prices = revisions.in_force(now);
    Json(System {
        version: env!("CARGO_PKG_VERSION").into(),
        build: state.build.into(),
        profile: state.profile.name.to_string(),
        uptime_seconds: uptime,
        // From the one store read `dead` made, so a transient failure cannot show both a working and a dead store.
        storage_ok: !dead.contains(&"store"),
        ready: dead.is_empty(),
        dead: dead.iter().map(|d| d.to_string()).collect(),
        ledger: LedgerStats {
            schema_version: state.ledger.db().schema_version().await.ok(),
            written: load(&stats.written),
            dropped: load(&stats.dropped),
            write_failures: load(&stats.write_failures),
            write_retries: load(&stats.write_retries),
            cache_map_orphans: load(&stats.cache_map_orphans),
            mirror_lagged: load(&stats.mirror_lagged),
            gaps: load(&stats.gaps),
            // 0 is the atomic's start value, an instant no gap stamped on the writer's clock reads.
            last_gap_at: Some(stats.last_gap_at.load(std::sync::atomic::Ordering::Relaxed))
                .filter(|&at| at != 0),
            channel_depth: phoebis_ledger::CHANNEL_DEPTH,
            queued: state.ledger.queued(),
            behind: state.ledger.behind(),
            behind_refusals: load(&stats.behind_refusals),
            degraded: state.ledger.degraded(),
            retrying: load(&stats.retrying),
            parked_priced: parked,
        },
        router: RouterStats {
            command_depth: phoebis_routing::COMMANDS,
            queued: state.router.queued(),
            dropped_reports,
            dropped_refusals: state.router.dropped_refusals(),
            writer: WriterStats {
                depth: writer.depth,
                deferred: writer.deferred,
                degraded: writer.degraded,
                failed_batches: writer.failed_batches,
            },
        },
        bus: state
            .bus
            .stats()
            .iter()
            .map(|(name, s)| BusSubscriber {
                subscriber: name.to_string(),
                dropped: load(&s.dropped),
                panics: load(&s.panics),
            })
            .collect(),
        pricing_unknown_models: state.pricing.unknown_models(),
        pricing: PricingSources {
            api_prices: PricingSource {
                path: state.settings.api_prices_path.clone(),
                source: revisions.source.clone(),
                effective: prices.effective.clone(),
                revisions: revisions.len(),
                next: revisions.pending(now).map(|t| t.effective.clone()),
            },
            subscription_costs: PricingSource {
                path: state.settings.subscription_costs_path.clone(),
                source: state.tables.source.clone(),
                effective: state.tables.revisions.in_force(now).effective.clone(),
                revisions: state.tables.revisions.len(),
                next: state
                    .tables
                    .revisions
                    .pending(now)
                    .map(|t| t.effective.clone()),
            },
        },
        gaps: gaps.iter().map(crate::requests::event_json).collect(),
        keepalive: KeepaliveStats {
            bus_gaps: keepalive_stats.warming.bus_gaps,
            retained_bytes: keepalive_stats.warming.retained_bytes,
            running_probes: keepalive_stats.warming.running_probes,
        },
        sessions: SessionsStats {
            agents: keepalive_stats.sessions.agents,
            entries: keepalive_stats.sessions.entries,
            live: keepalive_stats.sessions.live,
        },
    })
    .into_response()
}

/// An admin path nothing serves. Under the gate, so without a session it is the gate's 401 and nothing about
/// the surface leaks; with one it is a plain 404 the console can tell from the shell.
async fn unknown_admin_route() -> Response {
    failure(StatusCode::NOT_FOUND, "not found")
}

/// Runs the native post-login sequence against the control plane and turns its answers into the pending
/// identity an operator confirms, plus the bundle that confirmation would commit.
///
/// A failure is a detail rather than a response because the caller both answers with it and records it on the
/// session. Every way this fails is the upstream's fault, so the caller's status is always a bad gateway. No
/// detail here names a token: an upstream body is described, never quoted.
async fn exchange(
    state: &AdminState,
    session: &PairingSession,
    code: &str,
) -> Result<(PendingIdentity, NewBundle, ProfileResponse), String> {
    let body = exchange_body(
        state.profile,
        code,
        &session.redirect_uri,
        &session.pkce.verifier,
        &session.state,
    );
    let (head, raw) = control_send(state, ControlKind::Token, None, Some(body)).await?;
    if head.status != 200 {
        return Err(format!(
            "token exchange rejected with status {}",
            head.status
        ));
    }
    let token = parse_token_response(&raw).map_err(|error| oauth_detail("token", error))?;

    let answered = {
        let bearer = token.access_token.expose();
        // The measured login issues the profile lookup twice and the roles lookup once. Both are part of
        // what a login looks like on the wire, and the roles answer itself is not used here.
        let mut answered: Option<Bytes> = None;
        for _ in 0..2 {
            if let Ok((head, raw)) =
                control_send(state, ControlKind::Profile, Some(bearer), None).await
            {
                if head.status == 200 {
                    answered = Some(raw);
                }
            }
        }
        let _ = control_send(state, ControlKind::Roles, Some(bearer), None).await;
        answered
    };
    let Some(raw) = answered else {
        return Err("the profile lookup did not answer".to_string());
    };
    let profile = parse_profile(&raw).map_err(|error| oauth_detail("profile", error))?;

    // Cloned rather than moved: the confirm route stores the whole document once the credential commits, so
    // `profile` has to survive this function intact.
    let identity = PendingIdentity {
        account_uuid: profile.account_uuid.clone(),
        email: profile.email.clone(),
        organization_name: token
            .organization
            .as_ref()
            .and_then(|organization| organization.name.clone()),
        organization_uuid: profile.organization_uuid.clone(),
    };
    let now = (state.clock)();
    let bundle = token.into_bundle(now, state.profile.control.default_login_scopes);
    Ok((identity, bundle, profile))
}

async fn control_send(
    state: &AdminState,
    kind: ControlKind,
    bearer: Option<&str>,
    body: Option<Vec<u8>>,
) -> Result<(ResponseHead, Bytes), String> {
    let request = control_request(state.profile, kind, bearer, body);
    let host = kind.host(state.profile);
    state
        .control
        .send(request, host, CONTROL_TIMEOUT)
        .await
        .map_err(|error| format!("control request failed: {error}"))
}

// The error is a rendered HTTP response, returned once per request and dropped. Boxing it would buy a
// pointer chase and nothing else.
#[allow(clippy::result_large_err)]
pub(crate) fn found<T>(read: Result<Option<T>, StoreError>, missing: &str) -> Result<T, Response> {
    match read {
        Ok(Some(row)) => Ok(row),
        Ok(None) => Err(failure(StatusCode::NOT_FOUND, missing)),
        Err(error) => Err(store_failure(error)),
    }
}

// The error is a rendered HTTP response, as `found`'s is.
#[allow(clippy::result_large_err)]
pub(crate) fn account(state: &AdminState, id: &str) -> Result<AccountRow, Response> {
    found(state.store.account(id), "account not found")
}

/// The row a limit reset route acts on: a subscription account the poll asks.
// The error is a rendered HTTP response, as `found`'s is.
#[allow(clippy::result_large_err)]
fn limit_reset_account(state: &AdminState, id: &str) -> Result<AccountRow, Response> {
    let row = account(state, id)?;
    if row.kind != AccountKind::Oauth {
        return Err(failure(StatusCode::BAD_REQUEST, NOT_SUBSCRIPTION));
    }
    let extras = state
        .store
        .account_extras_of(id)
        .map_err(store_failure)?
        .unwrap_or_default();
    if !asked(&row, &extras) {
        return Err(failure_with_code(
            StatusCode::CONFLICT,
            "limit_reset_not_polled",
            NOT_POLLED,
        ));
    }
    Ok(row)
}

// The error is a rendered HTTP response, as `found`'s is.
#[allow(clippy::result_large_err)]
pub(crate) fn api_key(state: &AdminState, id: &str) -> Result<ApiKeyRow, Response> {
    found(state.store.api_key(id), "key not found")
}

// The error is a rendered HTTP response, as `found`'s is.
#[allow(clippy::result_large_err)]
pub(crate) fn pool(state: &AdminState, id: &str) -> Result<PoolRow, Response> {
    found(state.store.pool(id), "pool not found")
}

/// What every account row reads from the ledger and the registry, fetched once per list call.
pub(crate) struct AccountContext {
    pub cooldowns: Vec<CooldownRow>,
    /// Each viewed row's credential standing, read for every row under one store take.
    pub credentials: BTreeMap<String, CredentialStanding>,
    pub day: BTreeMap<String, u64>,
    pub extra: Vec<phoebis_ledger::ExtraUsageSampleRecord>,
    /// The newest polled extra-usage row per account, the one that carries the amounts a later head row lacks.
    pub extra_polled: Vec<phoebis_ledger::ExtraUsageSampleRecord>,
    /// The newest extra-usage row per account that carries a share, which a later head naming the reset alone lacks.
    pub extra_share: Vec<phoebis_ledger::ExtraUsageSampleRecord>,
    /// Each account's profile, subscription and term, read once, a list's in the read that answers its rows. A row the
    /// read lacks, one deleted since or every row after a failed read, reads its own.
    pub extras: BTreeMap<String, phoebis_store::AccountExtras>,
    /// The router's retry instant per `funding_required` account.
    pub funding_retries: BTreeMap<String, i64>,
    /// The router's windows per account, predicted at its clock, as the usage `GET` reads them.
    pub held: BTreeMap<String, UtilizationSample>,
    pub lifetime: BTreeMap<String, u64>,
    pub members: Vec<PoolMember>,
    pub overages: BTreeMap<String, OverageEvidence>,
    /// The router's projections per account under its pool's settings, absent for an account in no pool.
    pub projections: BTreeMap<String, AccountProjection>,
    pub quota: Vec<phoebis_ledger::QuotaSampleRecord>,
    /// The router's samples per account as the poll or a head reported them, no charge added and no reset rolled:
    /// the readings an account's windows draw.
    pub reported: BTreeMap<String, UtilizationSample>,
    /// Each account's uses of a limit reset by grant id and holder: the instant of the newest claim the upstream
    /// answered `reset` under each incarnation of the account's id, and under none for the claims recorded without one.
    pub reset_uses: BTreeMap<String, ResetUses>,
    /// The router's spend window per usage-based account, at its clock.
    pub spend_windows: BTreeMap<String, SpendWindow>,
    pub week: BTreeMap<String, u64>,
}

/// The shared windows `account`'s set lacks as the router holds it now, which a route strips from an own-window share
/// member it answers for that one account. Empty for an account the router holds no sample of and for one the
/// registry no longer lists, whose row keeps its shares as priced.
pub(crate) fn windows_lacked(
    reported: &BTreeMap<String, UtilizationSample>,
    account: &str,
) -> Vec<&'static str> {
    reported.get(account).map_or_else(Vec::new, |sample| {
        [FIVE_HOUR, SEVEN_DAY]
            .into_iter()
            .filter(|window| !sample.has_window(window))
            .collect()
    })
}

/// The router's samples per account as the poll or a head reported them, the sets `windows_lacked` reads. A router
/// that answers none reads as holding no sample, so every account keeps both shared windows.
pub(crate) async fn reported_samples(state: &AdminState) -> BTreeMap<String, UtilizationSample> {
    state
        .router
        .reported_samples()
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// The start of the console's session window at `now`, from which the keys and the sessions routes read the session
/// activity.
pub(crate) fn session_cutoff(state: &AdminState, now: i64) -> i64 {
    now - phoebis_routing::saturating_ms(state.session_expiry)
}

/// One `projections` ask per pool with members, each account keeping its own pool's answer: the registry holds an
/// account in one pool, and every figure reads that pool's settings.
async fn projections_by_account(
    state: &AdminState,
    members: &[PoolMember],
) -> BTreeMap<String, AccountProjection> {
    let pool_of: BTreeMap<&str, &str> = members
        .iter()
        .map(|m| (m.account_id.as_str(), m.pool_id.as_str()))
        .collect();
    let pools: std::collections::BTreeSet<&str> = pool_of.values().copied().collect();
    let mut out = BTreeMap::new();
    for pool_id in pools {
        for projection in state.router.projections(pool_id).await.unwrap_or_default() {
            if pool_of.get(projection.account_id.as_str()) == Some(&pool_id) {
                out.insert(projection.account_id.clone(), projection);
            }
        }
    }
    out
}

/// The projection of an account window as the router reads it, none without one.
fn projected_window<'a>(
    ctx: &'a AccountContext,
    account_id: &str,
    id: &str,
) -> Option<&'a WindowProjection> {
    ctx.projections.get(account_id)?.windows.get(id)
}

/// The account's slow-down entry in force as its pool's `projections` ask answered it.
fn slow_down_view(ctx: &AccountContext, account_id: &str) -> Option<AccountSlowDownView> {
    let entry = ctx.projections.get(account_id)?.slow_down?;
    Some(AccountSlowDownView {
        factor: entry.factor,
        speed: entry.speed,
        since: entry.span.map(|s| s.since),
        ramp: entry.span.map(|s| s.ramp),
        stretch_ms: entry.stretch_ms,
        threshold_ms: entry.threshold_ms,
        stretch_projection: entry.stretch_projection,
        hold_ms: entry.hold_ms,
    })
}

pub(crate) async fn account_context(
    state: &Arc<AdminState>,
    rows: &[AccountRow],
    extras: Result<BTreeMap<String, AccountExtras>, StoreError>,
) -> AccountContext {
    let now = (state.clock)();
    let hour = phoebis_ledger::hour_of(now);
    let (day_start, to) = phoebis_ledger::trailing_day_hours(now);
    let week_start = crate::lifetime::week_start(hour);
    let holders: Vec<(String, u64)> = rows
        .iter()
        .map(|row| (row.id.clone(), row.incarnation))
        .collect();
    // The projections ask each member's pool, so the registry is read before the join. A hop the runtime could not
    // run reads as both reads failing: no member and no credential standing.
    let (members, standings) = on_store(state, move |state| {
        let holders: Vec<(&str, u64)> = holders
            .iter()
            .map(|(id, incarnation)| (id.as_str(), *incarnation))
            .collect();
        Ok((
            state.store.all_pool_members().unwrap_or_default(),
            state.store.credential_standings(&holders),
        ))
    })
    .await
    .unwrap_or_default();
    // The whole read fails on one row that does not decode, so each account then reads its own and that row alone
    // answers no profile and no term.
    let extras = extras.unwrap_or_else(|error| {
        tracing::warn!(
            // An `Option` records nothing at `None`, so a list's line names no account.
            account = match rows {
                [row] => Some(tracing::field::display(&row.id)),
                _ => None,
            },
            %error,
            "the account view could not read the stored profiles and terms, so each account reads its own"
        );
        BTreeMap::new()
    });
    let credentials = rows
        .iter()
        .map(|row| row.id.clone())
        .zip(standings)
        .collect();
    let ledger = async {
        let old = state
            .old_totals
            .accounts
            .get(week_start, || {
                state
                    .ledger
                    .db()
                    .read(move |c| phoebis_ledger::account_request_counts(c, i64::MIN, week_start))
            })
            .await?;
        // One snapshot, so the seven reads are one state of the ledger.
        let read = state
            .ledger
            .db()
            .read_snapshot(move |c| {
                Ok((
                    phoebis_ledger::latest_quota(c, now)?,
                    phoebis_ledger::latest_extra_usage(c, now)?,
                    phoebis_ledger::latest_extra_usage_polled(c, now)?,
                    phoebis_ledger::latest_extra_usage_share(c, now)?,
                    phoebis_ledger::account_request_counts(c, day_start, to)?,
                    phoebis_ledger::account_request_counts(c, week_start, day_start)?,
                    phoebis_ledger::limit_reset_uses(c)?,
                ))
            })
            .await?;
        Ok::<_, phoebis_ledger::LedgerError>((old, read))
    };
    // Each read is a snapshot of its own, so they wait together and their order carries no meaning.
    let (ledger, cooldowns, funding_retries, held, projections, overages, reported, spend_windows) = tokio::join!(
        ledger,
        state.router.cooldowns(),
        state.router.funding_retries(),
        state.router.samples(),
        projections_by_account(state, &members),
        state.router.overages(),
        reported_samples(state),
        state.router.spend_windows(),
    );
    let (old, (quota, extra, extra_polled, extra_share, day, six_days, uses)) = match ledger {
        Ok(read) => read,
        Err(error) => {
            tracing::warn!(%error, "the account view could not read the ledger, so totals and windows are empty");
            Default::default()
        }
    };
    // The read takes the six days before the day, so the day's rows are read once, and the week joins the two here:
    // integer sums add exactly in any split.
    let week = crate::lifetime::lifetime_of(six_days, &day);
    let lifetime = crate::lifetime::lifetime_of(old, &week);
    AccountContext {
        cooldowns: cooldowns.unwrap_or_default(),
        credentials,
        day,
        extra,
        extra_polled,
        extra_share,
        extras,
        funding_retries: funding_retries.unwrap_or_default().into_iter().collect(),
        held: held.unwrap_or_default().into_iter().collect(),
        lifetime,
        projections,
        members,
        overages: overages.unwrap_or_default().into_iter().collect(),
        quota,
        reported,
        reset_uses: uses_by_account(uses),
        spend_windows: spend_windows.unwrap_or_default().into_iter().collect(),
        week,
    }
}

/// The accounts, one row each.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountList {
    /// Each row carries the account's fields, the same shape `GET /admin/accounts/{id}` answers at the top level.
    pub accounts: Vec<Account>,
}

/// An account as the registry, the router and the ledger see it.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Account {
    pub id: String,
    /// The pseudonym the companion's allowance route lists this account under.
    pub companion_id: String,
    /// `api_key` or `oauth`.
    #[schema(value_type = String, example = "api_key")]
    pub kind: AccountKind,
    pub label: String,
    pub enabled: bool,
    /// Set only on an `oauth` account. An `api_key` account always reads false.
    pub canceled: bool,
    /// Epoch milliseconds: when a profile read found the account's organization holding no plan, null while a plan
    /// stands. While it is set the usage poll sends the account no usage request and reads its profile every third
    /// poll, a quarter hour apart, the routing reads the account as past its end, the row answers the document the read
    /// found (`subscription.plan` `free`, and its `profile.organization_type`, `profile.billing_type` and
    /// `subscription.tier`), and a profile read or a pairing confirm that finds a plan clears it.
    pub plan_ended_at: Option<i64>,
    /// `disconnected`, `funding_required`, `reauth_required`, `ready` or `unpaired`.
    #[schema(value_type = String, example = "disconnected")]
    pub state: AccountState,
    /// Epoch milliseconds or null: the instant a `funding_required` account is next tried, null in any other state,
    /// and null after a restart until the first retry claims the account and stamps that request's instant.
    pub funding_retry_at: Option<i64>,
    pub identity: Option<AccountIdentity>,
    /// Never a token.
    pub credential: Option<AccountCredential>,
    pub lifecycle_generation: u64,
    /// The row's edit token, which `PATCH /admin/accounts/{id}` takes back as `expected_revision`.
    pub revision: u64,
    pub cooldowns: Vec<Cooldown>,
    pub overage: Option<Overage>,
    pub profile: Option<AccountProfile>,
    /// The whole object null for an `api_key` account or an `oauth` account with no profile document yet and not
    /// canceled.
    pub subscription: Option<AccountSubscription>,
    /// The account's quota windows: the router's reported sample first and the ledger's samples of the last day for
    /// the rest, the ledger's alone for an `api_key` account. A ledger sample of a shared window the account's window
    /// set lacks is left out. Empty for an account with no reading, and for an `oauth` account in the `disconnected` or
    /// `reauth_required` state or flagged `plan_ended_at`, whose last reading the view no longer answers.
    pub windows: Vec<AccountWindow>,
    /// The account's slow-down entry in force as the router reads it, null on an api_key account, an untiered account
    /// or one with no 5-hour reading, an account in no pool, a pool with the slow-down off, and an account no pinned
    /// selection has read since the last purge or restart.
    pub slow_down: Option<AccountSlowDownView>,
    /// The whole object null until an answer to a fast request carried the fast headers.
    pub fast_lane: Option<FastLane>,
    /// The claude.ai features whose scope the account's stored credential holds, in alphabetical order: empty for an
    /// `oauth` account with no stored credential, and null for an `api_key` account. A pairing stores the scopes the
    /// login granted, so an account paired before it asked for a feature's scope lacks that feature.
    #[schema(example = json!(["artifacts", "connectors"]))]
    pub feature_grants: Option<Vec<String>>,
    /// The account's limit resets. Null for an `api_key` account, for an account the poll does not ask (in the
    /// `disconnected`, `reauth_required` or `unpaired` state, or flagged `plan_ended_at`), for one whose limit resets
    /// were never read and for one whose last read carried none.
    pub limit_resets: Option<AccountLimitResets>,
    pub extra_usage: Option<ExtraUsage>,
    pub pool: Option<PoolMembership>,
    pub requests: RequestCounts,
    /// Null for an `api_key` account. For an `oauth` account `error`, `fetched_at`, `held_until` and `poll`, as
    /// `GET /admin/accounts/{id}/usage` answers them, so one list read carries every account's standing.
    pub usage: Option<UsageStanding>,
    /// True for an `oauth` account whose stored profile names a usage-based Enterprise seat (the rate-limit tier
    /// `default_claude_zero` or the seat tier `enterprise_usage_based`), false on every other row, an `api_key`
    /// account included. Such an account never reads as in overage, so `overage` answers null.
    pub usage_based: bool,
    /// The spend window of a usage-based account, null on every account the class does not hold.
    pub spend: Option<Spend>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountIdentity {
    pub email: String,
    pub account_uuid: String,
    pub organization_uuid: Option<String>,
}

/// The credential's standing.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountCredential {
    pub access_expires_at: i64,
    pub refresh_expires_at: Option<i64>,
    pub generation: u64,
    pub last_refresh_at: Option<i64>,
    /// The reason of the last failed or uncertain refresh, or of the last credential failure that opened no
    /// refresh (a backoff or a quarantine), whichever is newer.
    pub last_error: Option<String>,
    pub quarantined: bool,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cooldown {
    pub scope: String,
    pub until: i64,
    pub reason: String,
    pub window: String,
    pub set_at: i64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Overage {
    pub in_use: bool,
    pub since: Option<i64>,
    pub reset: Option<i64>,
    pub observed_at: i64,
}

/// Seven values read off the stored profile document as they are.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountProfile {
    /// Usually a string, null when the document lacks it.
    pub billing_type: Value,
    /// Usually a string, null when the document lacks it.
    pub display_name: Value,
    /// Usually a boolean, read from the document's `organization` as the tier is, null when the document lacks it
    /// there.
    pub has_extra_usage_enabled: Value,
    /// Usually a string, null when the document lacks it.
    pub organization_name: Value,
    /// Usually a string, null when the document lacks it.
    pub organization_type: Value,
    /// Usually a string (`Ultra` on the `default_claude_max_20x` tier), read from the document's `organization`, null
    /// when the document lacks it there.
    pub plan_display_name: Value,
    /// Usually a string, null when the document lacks it.
    pub rate_limit_tier: Value,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountSubscription {
    /// The plan the stored profile resolves to: `free`, `pro`, `max_5x`, `max_20x`, `max` (a Max organization whose
    /// tier names neither size), `team`, `enterprise` or `usage_based`, read from the organization type first and the
    /// rate-limit tier second, null while no stored document and no tier the table names stand. The console labels
    /// `max_20x` Ultra, `max_5x` Max and `max` Max (tier unknown).
    pub plan: Option<String>,
    /// Null when the profile lacks it.
    pub tier: Option<String>,
    /// Epoch milliseconds, null when the profile lacks it.
    pub since: Option<i64>,
    /// Epoch milliseconds, null when the profile lacks it.
    pub trial_ends_at: Option<i64>,
    /// The end the operator saved, standing only while `canceled` is set.
    pub ends_at: Option<i64>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountWindow {
    pub id: String,
    pub utilization: Option<f64>,
    pub resets_at: Option<i64>,
    /// The instant of the reading: the router's reported sample's, or the ledger row's own, the bucket's 300-second
    /// floor only for a row from before the samples carried one.
    pub observed_at: i64,
    /// The router's projection of the window at its horizon, null on an api_key account, a window the router holds no
    /// reading of and an account in no pool.
    pub projection: Option<f64>,
    /// When the projection is read: the earlier of the reset and the account's end on the 5-hour window, the
    /// earliest of five hours on, the reset and the end on a weekly one. Null where `projection` is.
    pub horizon: Option<i64>,
    /// The pins' burn on the window, in share per hour. Null where `projection` is.
    pub burn: Option<f64>,
    /// The pins' unpaced demand on the window, in share per hour. Null where `projection` is.
    pub demand: Option<f64>,
    /// The window's lead over pace at the answer's instant: the utilization less the share of the window elapsed
    /// toward the earlier of its reset and the account's end, the figure the engine sheds and cools by. Null while
    /// the utilization is unknown.
    pub lead: Option<f64>,
}

/// The slow-down entry the account's last pinned selection wrote, the figures its holds apply.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountSlowDownView {
    /// The burn the 5-hour window can still carry to its reset over the demand, from 0 to 1: under 1 the account is
    /// slowed.
    pub factor: f64,
    /// The speed the holds realized, which the demand divides the pins' burn by.
    pub speed: f64,
    /// Epoch milliseconds: when the factor first read under 1 since the span last closed, the instant the ramp grows
    /// from, kept through a return to 1 shorter than the span's two-minute wait. Null outside a span.
    pub since: Option<i64>,
    /// The share of the factor the holds apply, from 0 to 1 by the selection's own rule: 1 at the ceiling or once one
    /// burn average has passed since `since`, 0 at a factor of 1. Null outside a span.
    pub ramp: Option<f64>,
    /// How long before the reset the sessions' unpaced demand would pass the window's ceiling, 0 when it never does.
    pub stretch_ms: i64,
    /// The pool's `slow_down_stretch_seconds` at the read, in milliseconds.
    pub threshold_ms: i64,
    /// The share of the 5-hour window that the stretch test compares with the ceiling: the read's utilization plus the
    /// demand's increase until the read's horizon less `threshold_ms`. Null where that instant lies at or before the
    /// read.
    pub stretch_projection: Option<f64>,
    /// The pool's `slow_down_hold_seconds`, the longest one request waits, in milliseconds.
    pub hold_ms: i64,
}

/// The fast lane's input and output buckets as the router last read them off an answer's head.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FastLane {
    pub input: Option<LaneReading>,
    pub output: Option<LaneReading>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LaneReading {
    pub utilization: f64,
    pub resets_at: Option<i64>,
    pub observed_at: i64,
}

/// An account's one-time limit resets, as the block's last read and the claims since left them.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountLimitResets {
    /// Epoch milliseconds: the block's cooldown while it lies after the route's clock, else null.
    pub cooldown_until: Option<i64>,
    /// As the block reads it.
    pub eligible: bool,
    /// The Fable week's used share of the 7-day window as a fraction of 1, from the cached snapshot, null where the
    /// poll read none.
    pub fable_week_share: Option<f64>,
    /// In the block's order.
    pub grants: Vec<AccountLimitResetGrant>,
    /// As sent.
    pub ineligible_reason: Option<String>,
    /// The resets left on the grants that have not ended, at the route's clock.
    pub left: u32,
    /// Epoch milliseconds: the instant of the block's last read that answered 200.
    pub read_at: i64,
    /// An opaque token naming this account and this state of its block, which a use sends back as
    /// `expected_revision`. A pairing and a claim's fold move it, and an account deleted and created again under the
    /// same id never answers a token its predecessor did.
    pub revision: u64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AccountLimitResetGrant {
    /// The window names that block the grant, in the router's names, empty where none.
    pub blocking: Vec<String>,
    /// The window names the grant clears, in the router's names, an unknown one as sent.
    pub clears: Vec<String>,
    /// Epoch milliseconds: the grant's end.
    pub ends_at: i64,
    /// As sent.
    pub id: String,
    /// `fable`, `full`, `session`, `weekly` or the upstream's `type` as sent.
    pub kind: String,
    /// As sent.
    pub label: String,
    /// The upstream's `unavailable_reason` as sent for a `blocked` grant, null on every other state.
    pub reason: Option<String>,
    /// The grant's count, after the fold of a claim's answer.
    pub resets_left: u32,
    /// As sent.
    pub resets_total: u32,
    /// Epoch milliseconds: the grant's start.
    pub starts_at: i64,
    /// `blocked`, `cooldown`, `ended`, `paused`, `usable`, `used` or `waiting`.
    pub state: String,
    /// Epoch milliseconds: the use through this router, null on a grant with a reset left and on one used elsewhere.
    /// The use is the newest `limit_reset_claimed` row with the outcome `used` whose `incarnation` is the account
    /// row's, or that carries no `incarnation` and is not older than the account row, so a use by an earlier holder of
    /// the id does not show.
    pub used_at: Option<i64>,
}

/// What `POST /admin/accounts/{id}/limit-resets/read` answers.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitResetsRead {
    /// Null where the read landed, else the poll's sentence for a plan that ended, or the usage service's sentence for
    /// a read the hold refused or that failed, in which case `limit_resets` is the stored member.
    pub error: Option<String>,
    /// The member as it stands after the call.
    pub limit_resets: Option<AccountLimitResets>,
}

/// What `POST /admin/accounts/{id}/limit-resets/{grant}/use` answers for a claim whose answer the router parsed,
/// which names a `result`.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LimitResetUse {
    /// The answer's windows in the router's names, empty where it names none.
    pub cleared: Vec<String>,
    /// Epoch milliseconds: the answer's instant.
    pub cooldown_until: Option<i64>,
    /// The account's member as it stands after the reads that follow the claim.
    pub limit_resets: Option<AccountLimitResets>,
    /// The router's class: `refused`, `unsettled` or `used`.
    pub outcome: String,
    /// As sent.
    pub reason: Option<String>,
    /// The answer's count.
    pub resets_left: Option<u32>,
    /// The upstream's word as sent, a word the router does not know included.
    pub result: String,
    /// Epoch milliseconds: the answer's instant.
    pub weekly_resets_at: Option<i64>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExtraUsage {
    pub currency: Option<String>,
    pub disabled_reason: Option<String>,
    pub in_use: Option<bool>,
    pub is_enabled: bool,
    pub monthly_limit: Option<i64>,
    pub used_credits: Option<i64>,
    pub utilization: Option<f64>,
    pub observed_at: i64,
}

/// A usage-based seat's spend window: the poll's amounts, the newest share and the window's reset.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Spend {
    /// Null while no polled row of the last day carries the amounts.
    pub amounts: Option<SpendAmounts>,
    /// The share as a fraction: the router's wherever it holds a reading of the seat, else the stored `utilization` of
    /// the newest row of the last day, of any source, that carries one. Null where the share it reads is none and once
    /// the reset the share was read under has passed, the amounts drawn with no meter then.
    pub utilization: Option<f64>,
    /// Epoch milliseconds: the window's reset as the router reads it, the estimate where the router answers none.
    pub resets_at: i64,
    /// `head` for the newest head's reset while it is ahead of now, else `estimated` for 00:00 UTC on the first of
    /// the next calendar month.
    #[schema(example = "estimated")]
    pub reset_source: String,
    /// The newest row's instant, null without a row.
    pub observed_at: Option<i64>,
}

/// The polled row's `spend` figures, or its `extra_usage` amounts where the body carried no `spend` object.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SpendAmounts {
    pub currency: String,
    /// The currency's minor-unit exponent.
    pub exponent: u8,
    /// Null where the body sets no limit: the spend alone, no bar.
    pub limit_minor: Option<i64>,
    pub used_minor: i64,
    /// Epoch milliseconds: the polled row's instant.
    pub polled_at: i64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PoolMembership {
    pub pool_id: String,
    pub priority: u32,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestCounts {
    pub last_24h: u64,
    pub last_7d: u64,
    pub lifetime: u64,
}

/// The poll's standing on an `oauth` account, as `GET /admin/accounts/{id}/usage` answers it.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UsageStanding {
    pub error: Option<String>,
    pub fetched_at: Option<i64>,
    /// The instant the next attempt may run while the account is held, Unix milliseconds, null otherwise.
    pub held_until: Option<i64>,
    pub poll: Option<PollStatusView>,
}

/// The poll's standing. The instants are Unix milliseconds, `backoff_since` null outside a run of 429s and
/// `next_attempt_at` null once the account's next slot may ask it.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollStatusView {
    pub backoff_since: Option<i64>,
    pub last_attempt_at: i64,
    pub last_clean_at: Option<i64>,
    /// The message of the last attempt that was not clean, null after a clean one.
    pub last_error: Option<String>,
    /// `clean`, `failed`, or `rate_limited`.
    #[schema(value_type = String, example = "clean")]
    pub last_outcome: PollOutcome,
    pub next_attempt_at: Option<i64>,
    pub rate_limited_in_a_row: u32,
}

/// The poll's latest snapshot and standing, or the error that stands in for a snapshot when there is none, with
/// every other member null or empty.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Usage {
    pub account_id: String,
    pub error: Option<String>,
    pub extra_usage: Option<UsageExtra>,
    pub fable_window: Option<UsageWindowView>,
    pub fetched_at: Option<i64>,
    /// The instant the next attempt may run while the account is held, Unix milliseconds, null otherwise, the
    /// instant the poll's `next_attempt_at` names.
    pub held_until: Option<i64>,
    /// Zero is the unstamped generation, as the ledger stamps a row it has no identity for.
    pub identity_generation: u64,
    /// Null until the poll first asks.
    pub poll: Option<PollStatusView>,
    pub raw_keys: Vec<String>,
    pub windows: Vec<UsageWindowView>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UsageWindowView {
    pub key: String,
    pub resets_at: Option<i64>,
    pub utilization: Option<f64>,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UsageExtra {
    pub currency: Option<String>,
    pub disabled_reason: Option<String>,
    pub is_enabled: bool,
    pub monthly_limit: Option<i64>,
    pub used_credits: Option<i64>,
    pub utilization: Option<f64>,
}

/// Whether an API key still works, for an `api_key` account only, asked over the cheapest authenticated endpoint
/// there is: the catalog discovery, against the account's own host.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Verify {
    pub ok: bool,
    /// The upstream HTTP status.
    pub status: u16,
}

/// Never a token, in any branch: an account view is the one place a credential could plausibly be shown
/// and must not be.
pub(crate) async fn account_json(state: &Arc<AdminState>, row: &AccountRow) -> Account {
    let account_id = row.id.clone();
    let extras = on_store(state, move |state| {
        state.store.account_extras_of(&account_id)
    })
    .await
    .map(|extras| {
        extras
            .map(|extras| (row.id.clone(), extras))
            .into_iter()
            .collect()
    });
    let ctx = account_context(state, std::slice::from_ref(row), extras).await;
    account_view(state, row, &ctx).await
}

/// The view over a context the caller already holds, so listing every account asks the router and the
/// ledger once.
async fn account_view(state: &Arc<AdminState>, row: &AccountRow, ctx: &AccountContext) -> Account {
    let overage = ctx.overages.get(&row.id);
    let standing = ctx.credentials.get(&row.id);
    let credential = standing.and_then(|s| s.metadata.as_ref().ok()?.as_ref());
    let attempt = standing.and_then(|s| s.last_attempt.as_ref().ok()?.as_ref());
    // Past the refresh manager's floor a retry opens beside an `uncertain` attempt, and a retry that fails leaves
    // that attempt open, so the flag reads every open attempt of this holder rather than the newest alone: any
    // one of them is what a restart quarantines the account for.
    let quarantined = standing.is_some_and(|s| matches!(s.pending, Ok(true)));
    // A failure that opened no attempt (a backoff or a quarantine) still updates the credential row, so
    // whichever of the two landed last is the one that answers `credential.last_error`.
    let attempt_error = attempt
        .filter(|attempt| {
            matches!(
                attempt.settled(),
                Some(Settled::Failed | Settled::Superseded | Settled::Uncertain)
            )
        })
        .and_then(|attempt| attempt.resolved_at.map(|at| (at, attempt.detail.clone())));
    // A row the context lacks reads its own and warns nothing, since a failed whole read already warned.
    let read_extras;
    let extras = match ctx.extras.get(&row.id) {
        Some(extras) => extras,
        None => {
            let account_id = row.id.clone();
            read_extras = on_store(state, move |state| {
                state.store.account_extras_of(&account_id)
            })
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
            &read_extras
        }
    };
    let profile = extras.profile.as_ref().map(|p| AccountProfile {
        billing_type: p["organization"]["billing_type"].clone(),
        display_name: p["account"]["display_name"].clone(),
        has_extra_usage_enabled: p["organization"]["has_extra_usage_enabled"].clone(),
        organization_name: p["organization"]["name"].clone(),
        organization_type: p["organization"]["organization_type"].clone(),
        plan_display_name: p["organization"]["plan_display_name"].clone(),
        rate_limit_tier: p["organization"]["rate_limit_tier"].clone(),
    });
    // The stored flag and end read off the term, which needs no profile, so a canceled account answers them even
    // before it ever pairs.
    let term = &extras.term;
    let now = (state.clock)();
    let end = phoebis_routing::term::end_of(term, now);
    let (canceled, ends_at) = term.cancellation.stored_pair();
    // Null until the account has paired and a profile document exists, unless the operator has canceled it:
    // a canceled, unpaired OAuth row still has an end to report, so the flag joins `profile.is_some()` here.
    let subscription =
        (row.kind == AccountKind::Oauth && (profile.is_some() || canceled)).then(|| {
            AccountSubscription {
                plan: term.plan.clone(),
                tier: term.tier.clone(),
                since: term.since,
                trial_ends_at: term.trial_ends_at,
                ends_at,
            }
        });
    // The token manager hands out no token for an `oauth` account in either state, and a flagged account's poll is
    // paused and its routing reads it as past its end, so neither the poll nor a request reads the account until it
    // pairs again, or for a flagged one until a pairing or a profile read finds a plan: what the router and the ledger
    // still hold is its last reading, which both paths below would draw as live.
    let windows_withheld = row.kind == AccountKind::Oauth
        && (matches!(
            row.state,
            AccountState::Disconnected | AccountState::ReauthRequired
        ) || term.plan_ended_at.is_some());
    // The router holds a reading the moment the poll or a head reports it, while the ledger's row waits on the writer,
    // so a refresh's reading shows as soon as the refresh answers. The ledger's rows fill each plan window the router
    // holds no reading of, and every window of an api_key account.
    let reported = ctx
        .reported
        .get(&row.id)
        .filter(|_| row.kind == AccountKind::Oauth && !windows_withheld);
    let window = |name: &str,
                  utilization: Option<f64>,
                  resets_at: Option<i64>,
                  observed_at: i64,
                  lead: Option<f64>| {
        let id = account_window_id(name);
        let projected = projected_window(ctx, &row.id, id);
        AccountWindow {
            id: id.to_string(),
            utilization,
            resets_at,
            observed_at,
            projection: projected.map(|w| w.projection),
            horizon: projected.map(|w| w.horizon),
            burn: projected.map(|w| w.burn),
            demand: projected.map(|w| w.demand),
            lead,
        }
    };
    let mut windows: Vec<AccountWindow> = reported
        .map(|sample| held_windows(sample, end, now))
        .unwrap_or_default()
        .into_iter()
        .map(|(name, reading, lead)| {
            window(
                &name,
                Some(reading.utilization),
                reading.reset,
                reading.observed_at,
                Some(lead),
            )
        })
        .collect();
    windows.extend(
        ctx.quota
            .iter()
            .filter(|q| !windows_withheld && q.account_id == row.id)
            .filter(|q| {
                !reported
                    .is_some_and(|s| is_plan_window(&q.window) && s.reading(&q.window).is_some())
            })
            // A row the ledger kept from before the poll that dropped its window is no window of the account.
            .filter(|q| reported.is_none_or(|s| s.has_window(&q.window)))
            .map(|q| {
                window(
                    &q.window,
                    q.utilization,
                    q.reset_at,
                    q.observed_at,
                    q.utilization
                        .map(|u| lead_over_pace(&q.window, u, q.reset_at, end, now)),
                )
            }),
    );
    // The Fable week reaches the list under one id from up to three sources, so one row stands per id: the newest
    // reading, the router's on a tie.
    let mut one_per_id: Vec<AccountWindow> = Vec::with_capacity(windows.len());
    for window in windows {
        match one_per_id.iter_mut().find(|kept| kept.id == window.id) {
            Some(kept) if kept.observed_at < window.observed_at => *kept = window,
            Some(_) => {}
            None => one_per_id.push(window),
        }
    }
    let windows = one_per_id;
    let held = ctx.held.get(&row.id);
    let fast_lane = held.and_then(fast_lane_json);
    // The router may hold an entry for a mark whose write landed nowhere, so the registry's state decides.
    let funding_retry_at = (row.state == AccountState::FundingRequired)
        .then(|| ctx.funding_retries.get(&row.id).copied())
        .flatten();
    // Chosen as the usage `GET` chooses its answer, over the router's windows the list already read once, so one list
    // read carries every account's standing. The poll never reads an API-key account.
    let usage = (row.kind == AccountKind::Oauth).then(|| {
        let (status, latest) = state.usage.standing_for(row);
        let (poll, unread) = poll_standing(row, status);
        let answer = match usage_source(latest, |latest| latest.has_windows, held) {
            Some(UsageSource::Latest(latest)) => Ok((None, latest.fetched_at)),
            Some(UsageSource::Held { observed_at, .. }) => Ok((None, observed_at)),
            Some(UsageSource::Stale(latest)) => Ok((latest.error, latest.fetched_at)),
            None => Err(unread),
        };
        usage_standing(answer, poll.as_ref())
    });
    Account {
        id: row.id.clone(),
        companion_id: state.store.companion_key().pseudonym(&row.id),
        kind: row.kind,
        label: row.label.clone(),
        enabled: row.enabled,
        canceled,
        plan_ended_at: term.plan_ended_at,
        state: row.state,
        funding_retry_at,
        identity: row.identity.as_ref().map(|identity| AccountIdentity {
            email: identity.email.clone(),
            account_uuid: identity.account_uuid.clone(),
            organization_uuid: identity.organization_uuid.clone(),
        }),
        credential: credential.map(|credential| AccountCredential {
            access_expires_at: credential.expires_at,
            refresh_expires_at: credential.refresh_expires_at,
            generation: credential.generation,
            last_refresh_at: attempt.and_then(|attempt| attempt.resolved_at),
            last_error: match (&attempt_error, credential.last_error.as_ref()) {
                (Some((at, detail)), Some(text)) => {
                    // A tie favors the credential error: a backoff recorded right after the attempt that
                    // armed it lands in the same millisecond on the store's clock as often as not.
                    if credential.last_error_at >= *at {
                        Some(text.clone())
                    } else {
                        detail.clone()
                    }
                }
                (Some((_, detail)), None) => detail.clone(),
                (None, Some(text)) => Some(text.clone()),
                (None, None) => None,
            },
            quarantined,
        }),
        lifecycle_generation: row.lifecycle_generation,
        revision: row.edit_token(),
        cooldowns: ctx
            .cooldowns
            .iter()
            .filter(|cooldown| cooldown.account_id == row.id)
            .map(|cooldown| Cooldown {
                scope: cooldown.scope.to_string(),
                until: cooldown.until,
                reason: cooldown.reason.clone(),
                window: cooldown.window.clone(),
                set_at: cooldown.set_at,
            })
            .collect(),
        // A usage-based seat's overage family is its spend window, so no evidence the router or a head row from before
        // the class holds reads as overage on it.
        overage: overage
            .filter(|_| !term.usage_based)
            .map(|overage| Overage {
                in_use: overage.in_use,
                since: overage.since,
                reset: overage.reset,
                observed_at: overage.observed_at,
            }),
        profile,
        subscription,
        windows,
        slow_down: slow_down_view(ctx, &row.id),
        fast_lane,
        feature_grants: (row.kind == AccountKind::Oauth).then(|| {
            let stored: Vec<&str> =
                credential.map_or_else(Vec::new, |c| c.scopes.split_whitespace().collect());
            let scopes = &state.profile.feature_scopes;
            Feature::ALL
                .into_iter()
                .filter(|feature| {
                    stored.contains(&match feature {
                        Feature::Artifacts => scopes.artifacts,
                        Feature::Connectors => scopes.connectors,
                    })
                })
                .map(|feature| feature.as_str().to_string())
                .collect()
        }),
        limit_resets: limit_resets_view(
            state,
            row,
            extras,
            ctx.reset_uses.get(&row.id).unwrap_or(&NO_USES),
            now,
        ),
        // The amounts come from the newest polled row, since a head row carries none, the share from the newest row
        // that carries one, and the rest from the newest row of any source.
        extra_usage: ctx.extra.iter().find(|e| e.account_id == row.id).map(|e| {
            let polled = ctx.extra_polled.iter().find(|p| p.account_id == row.id);
            let shared = ctx.extra_share.iter().find(|p| p.account_id == row.id);
            ExtraUsage {
                currency: polled.and_then(|p| p.currency.clone()),
                disabled_reason: e.disabled_reason.clone(),
                in_use: e.in_use.filter(|_| !term.usage_based),
                is_enabled: e.is_enabled,
                monthly_limit: polled.and_then(|p| p.monthly_limit),
                used_credits: polled.and_then(|p| p.used_credits),
                utilization: shared.and_then(|p| p.utilization),
                observed_at: e.bucket * 1_000,
            }
        }),
        pool: ctx
            .members
            .iter()
            .find(|m| m.account_id == row.id)
            .map(|m| PoolMembership {
                pool_id: m.pool_id.clone(),
                priority: m.priority,
            }),
        requests: RequestCounts {
            last_24h: ctx.day.get(&row.id).copied().unwrap_or(0),
            last_7d: ctx.week.get(&row.id).copied().unwrap_or(0),
            lifetime: ctx.lifetime.get(&row.id).copied().unwrap_or(0),
        },
        usage,
        usage_based: term.usage_based,
        spend: term.usage_based.then(|| spend_view(ctx, &row.id, now)),
    }
}

static NO_USES: ResetUses = BTreeMap::new();

/// The row's `limit_resets` member at `now`: null for an account the poll does not ask and for one with no stored
/// block. `uses` is the account's uses by grant id and holder.
fn limit_resets_view(
    state: &AdminState,
    row: &AccountRow,
    extras: &AccountExtras,
    uses: &ResetUses,
    now: i64,
) -> Option<AccountLimitResets> {
    // Nothing refreshes the block of an account the poll does not ask, so no card offers a reset from it.
    if !asked(row, extras) {
        return None;
    }
    let block = LimitResets::stored(extras)?;
    let states = grant_states(&block, now);
    let left = resets_left(&block, now);
    let grants = block
        .grants
        .into_iter()
        .zip(states)
        .map(|(grant, state)| {
            // A grant with no reset left shows the newest use recorded under the row's incarnation, or under none and
            // not older than the row's `created_at`. A use under another incarnation, whatever its instant, and one
            // under none dated before the row was created belong to an earlier holder of the id.
            let used_at = uses
                .get(&grant.id)
                .filter(|_| grant.resets_left == 0)
                .and_then(|holders| {
                    holders
                        .iter()
                        .filter(|(incarnation, at)| match incarnation {
                            Some(incarnation) => *incarnation == row.incarnation,
                            None => **at >= extras.created_at,
                        })
                        .map(|(_, at)| *at)
                        .max()
                });
            AccountLimitResetGrant {
                blocking: grant.blocking,
                clears: grant.clears,
                ends_at: grant.ends_at,
                id: grant.id,
                kind: grant.kind,
                label: grant.label,
                reason: state.reason,
                resets_left: grant.resets_left,
                resets_total: grant.resets_total,
                starts_at: grant.starts_at,
                state: state.state.as_str().into(),
                used_at,
            }
        })
        .collect();
    Some(AccountLimitResets {
        // Null once passed, so no page compares it with a clock to hide it.
        cooldown_until: block.cooldown_until.filter(|until| *until > now),
        eligible: block.eligible,
        fable_week_share: state.usage.fable_week_share_for(row),
        grants,
        ineligible_reason: block.ineligible_reason,
        left,
        read_at: extras.limit_resets_read_at?,
        revision: limit_resets_token(row.incarnation, extras.limit_resets_epoch),
    })
}

/// A usage-based seat's spend window: the amounts from the newest polled row, the instant from the newest row of any
/// source, and the reset from the router's window. The share and its lapse are the router's wherever it holds a reading
/// of the seat, so the meter lifts where the hold does, and otherwise the share of the newest row that carries one,
/// lapsing where `now` reaches the reset that row's reading was taken under.
fn spend_view(ctx: &AccountContext, account_id: &str, now: i64) -> Spend {
    let polled = ctx.extra_polled.iter().find(|e| e.account_id == account_id);
    let newest = ctx.extra.iter().find(|e| e.account_id == account_id);
    let shared = ctx.extra_share.iter().find(|e| e.account_id == account_id);
    let amounts = polled.and_then(|p| {
        let polled_at = p.bucket * 1_000;
        match p.spend_used_minor {
            Some(used_minor) => Some(SpendAmounts {
                currency: p.spend_currency.clone()?,
                exponent: p.spend_exponent?,
                limit_minor: p.spend_limit_minor,
                used_minor,
                polled_at,
            }),
            // A row the body's `spend` object did not fill stores no exponent, and the endpoint's currencies carry two
            // decimals.
            None => Some(SpendAmounts {
                currency: p.currency.clone()?,
                exponent: 2,
                limit_minor: p.monthly_limit,
                used_minor: p.used_credits?,
                polled_at,
            }),
        }
    });
    // The router lapses its share at the reset it read the share under, a held head's included, which the ledger's row
    // does not keep. The row serves a router that answers no window, stopped or on a snapshot that predates the class,
    // and one that holds no reading of the seat.
    let utilization = match ctx
        .spend_windows
        .get(account_id)
        .filter(|window| window.observed_at.is_some())
    {
        Some(window) => window.utilization,
        None => shared.and_then(|e| {
            let reset = phoebis_routing::spend_reading_reset(e.bucket * 1_000, e.overage_reset);
            e.utilization.filter(|_| now < reset)
        }),
    };
    // A router that answers no window for the seat, a stopped one or one whose snapshot predates the class, leaves the
    // estimate.
    let (resets_at, reset_source) = ctx.spend_windows.get(account_id).map_or_else(
        || {
            (
                phoebis_routing::spend_reset_estimate(now),
                SpendResetSource::Estimated,
            )
        },
        |window| (window.reset, window.reset_source),
    );
    Spend {
        amounts,
        utilization,
        resets_at,
        reset_source: reset_source.as_str().to_string(),
        observed_at: newest.map(|e| e.bucket * 1_000),
    }
}

/// The router's plan windows under its own names, each with its lead over pace at `now` toward the earlier of its reset
/// and the account's `end`: what both the usage `GET` and the account view show when they read the router's windows.
fn held_windows(
    sample: &UtilizationSample,
    end: Option<i64>,
    now: i64,
) -> Vec<(String, WindowReading, f64)> {
    sample
        .windows
        .iter()
        .filter(|(name, _)| is_plan_window(name))
        .map(|(name, reading)| {
            let lead = reading.utilization
                - phoebis_routing::elapsed_share_at(name, reading.reset, end, now);
            (name.clone(), reading.clone(), lead)
        })
        .collect()
}

/// The fast lane's input and output buckets as the router last read them off an answer's head; `None` while it
/// holds neither, since only an answer to a fast request carries them.
fn fast_lane_json(sample: &UtilizationSample) -> Option<FastLane> {
    let reading = |window: &str| {
        sample.reading(window).map(|r| LaneReading {
            utilization: r.utilization,
            resets_at: r.reset,
            observed_at: r.observed_at,
        })
    };
    let (input, output) = (
        reading(phoebis_relay::FAST_INPUT),
        reading(phoebis_relay::FAST_OUTPUT),
    );
    (input.is_some() || output.is_some()).then_some(FastLane { input, output })
}

/// The reading that answers an account's usage, chosen by `usage_source` for the usage `GET`, which reads the whole
/// snapshot, and for every account row, which reads only the standing's members of it.
enum UsageSource<'a, T> {
    /// The poll's latest snapshot holds windows, so it answers with no error.
    Latest(T),
    /// The router's plan windows answer beside the rest of `latest`, the newest of them read at `observed_at`.
    Held {
        latest: Option<T>,
        sample: &'a UtilizationSample,
        observed_at: i64,
    },
    /// Neither holds a window, so the latest snapshot answers as it stands, its error included.
    Stale(T),
}

/// The poll's `latest` snapshot while it holds windows, else the router's `held` plan windows, else `latest` as it
/// stands. `None` while neither holds anything, where the caller's unread sentence answers.
fn usage_source<'a, T>(
    latest: Option<T>,
    has_windows: impl FnOnce(&T) -> bool,
    held: Option<&'a UtilizationSample>,
) -> Option<UsageSource<'a, T>> {
    if latest.as_ref().is_some_and(has_windows) {
        return latest.map(UsageSource::Latest);
    }
    let newest = held.and_then(|sample| {
        let observed_at = sample
            .windows
            .iter()
            .filter(|(name, _)| is_plan_window(name))
            .map(|(_, reading)| reading.observed_at)
            .max()?;
        Some((sample, observed_at))
    });
    match newest {
        Some((sample, observed_at)) => Some(UsageSource::Held {
            latest,
            sample,
            observed_at,
        }),
        None => latest.map(UsageSource::Stale),
    }
}

/// What the `GET` answers from the poll's `latest` snapshot and the router's `held` sample of the account, whose end
/// is `end` at `now`.
fn compose_usage(
    id: &str,
    latest: Option<UsageSnapshot>,
    held: Option<&UtilizationSample>,
    end: Option<i64>,
    now: i64,
) -> Option<UsageSnapshot> {
    let answer = match usage_source(latest, UsageSnapshot::has_windows, held)? {
        UsageSource::Latest(snapshot) => UsageSnapshot {
            error: None,
            ..snapshot
        },
        UsageSource::Stale(snapshot) => snapshot,
        UsageSource::Held {
            latest,
            sample,
            observed_at,
        } => {
            // The router reads a utilization as a fraction, and the endpoint's windows carry a percentage.
            let window = |(name, reading, _): &(String, WindowReading, f64)| UsageWindow {
                key: if name == SEVEN_DAY_FABLE {
                    FABLE_WINDOW_KEY.to_string()
                } else {
                    name.clone()
                },
                utilization: Some(reading.utilization * 100.0),
                resets_at: reading.reset,
            };
            let readings = held_windows(sample, end, now);
            let windows: Vec<UsageWindow> = readings
                .iter()
                .filter(|(name, _, _)| name != SEVEN_DAY_FABLE)
                .map(window)
                .collect();
            let fable = readings
                .iter()
                .find(|(name, _, _)| name == SEVEN_DAY_FABLE)
                .map(window);
            UsageSnapshot {
                account_id: id.to_string(),
                identity_generation: latest.as_ref().map_or(0, |s| s.identity_generation),
                fetched_at: observed_at,
                windows,
                fable_window: fable,
                extra_usage: latest.as_ref().and_then(|s| s.extra_usage.clone()),
                spend: latest.as_ref().and_then(|s| s.spend.clone()),
                raw_keys: latest.map(|s| s.raw_keys).unwrap_or_default(),
                error: None,
                fable_week_share: None,
            }
        }
    };
    Some(answer)
}

/// The poll's standing as the usage `GET` and every account row answer it.
fn poll_json(status: &PollStatus) -> PollStatusView {
    PollStatusView {
        backoff_since: status.backoff_since,
        last_attempt_at: status.last_attempt_at,
        last_clean_at: status.last_clean_at,
        last_error: status.last_error.clone(),
        last_outcome: status.last_outcome,
        next_attempt_at: status.next_attempt_at,
        rate_limited_in_a_row: status.rate_limited_in_a_row,
    }
}

/// The standing the usage `GET` and every account row answer: `answer` is the answer's error and instant, or the
/// error that stands in for an answer when there is none.
fn usage_standing(
    answer: Result<(Option<String>, i64), &str>,
    poll: Option<&PollStatus>,
) -> UsageStanding {
    let (error, fetched_at) = match answer {
        Ok((error, fetched_at)) => (error, Some(fetched_at)),
        Err(error) => (Some(error.to_string()), None),
    };
    UsageStanding {
        error,
        fetched_at,
        // The hold lives in the poll status, so its next attempt is the hold's deadline.
        held_until: poll.and_then(|p| p.next_attempt_at),
        poll: poll.map(poll_json),
    }
}

/// `snapshot` is the answer, or the error that stands in for it when there is none.
fn usage_json(
    id: &str,
    snapshot: Result<&UsageSnapshot, &str>,
    poll: Option<&PollStatus>,
) -> Usage {
    let UsageStanding {
        error,
        fetched_at,
        held_until,
        poll,
    } = usage_standing(
        snapshot.map(|snapshot| (snapshot.error.clone(), snapshot.fetched_at)),
        poll,
    );
    let Ok(snapshot) = snapshot else {
        // Zero is the unstamped generation, as the ledger stamps a row it has no identity for.
        return Usage {
            account_id: id.to_string(),
            error,
            extra_usage: None,
            fable_window: None,
            fetched_at,
            held_until,
            identity_generation: 0,
            poll,
            raw_keys: vec![],
            windows: vec![],
        };
    };
    let window = |window: &UsageWindow| UsageWindowView {
        key: window.key.clone(),
        resets_at: window.resets_at,
        utilization: window.utilization,
    };
    Usage {
        account_id: snapshot.account_id.clone(),
        error,
        extra_usage: snapshot.extra_usage.as_ref().map(|extra| UsageExtra {
            currency: extra.currency.clone(),
            disabled_reason: extra.disabled_reason.clone(),
            is_enabled: extra.is_enabled,
            monthly_limit: extra.monthly_limit,
            used_credits: extra.used_credits,
            utilization: extra.utilization,
        }),
        fable_window: snapshot.fable_window.as_ref().map(window),
        fetched_at,
        held_until,
        identity_generation: snapshot.identity_generation,
        poll,
        raw_keys: snapshot.raw_keys.clone(),
        windows: snapshot.windows.iter().map(window).collect(),
    }
}

fn reported_status(session: &PairingSession) -> &'static str {
    match session.status {
        PairingStatus::Canceled => "canceled",
        PairingStatus::CodeReceived { .. } => "code_received",
        PairingStatus::Confirmed => "confirmed",
        PairingStatus::Confirming { .. } => "confirming",
        PairingStatus::Exchanged { .. } => "exchanged",
        PairingStatus::Expired => "expired",
        PairingStatus::Failed(_) => "failed",
        PairingStatus::Pending => "pending",
    }
}

/// A `serde_json` failure quotes the value it tripped on, and a token response is made of credentials,
/// so only the shape complaints this crate writes itself are passed back to the caller.
fn oauth_detail(what: &str, error: OauthError) -> String {
    match error {
        OauthError::Malformed(detail) => format!("{what} response: {detail}"),
        OauthError::Json(_) | OauthError::UsageJson(_) => {
            format!("{what} response was not the JSON this endpoint returns")
        }
    }
}

fn pairing_failure(error: PairingError) -> Response {
    let status = match error {
        PairingError::AlreadyConsumed | PairingError::Busy | PairingError::Expired => {
            StatusCode::CONFLICT
        }
        // A pairing session id is an unguessable handle; answering a non-owner with anything but "not
        // found" would tell them the handle they hold is real.
        PairingError::Forbidden | PairingError::NotFound => StatusCode::NOT_FOUND,
        PairingError::Invalid(_) | PairingError::RedirectMismatch | PairingError::StateMismatch => {
            StatusCode::BAD_REQUEST
        }
    };
    let error = match error {
        PairingError::Forbidden => PairingError::NotFound,
        other => other,
    };
    failure(status, &error.to_string())
}

/// The row is already written; a snapshot that could not be rebuilt is reported rather than hidden, because
/// until the next successful reload the router still authenticates and routes by the old registry.
pub(crate) async fn reload_or_refuse(
    reload: tokio::task::JoinHandle<Result<(), ReloadError>>,
) -> Result<(), Response> {
    let reloaded = match reload.await {
        Ok(reloaded) => reloaded,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // The runtime cancels the reload's task only at its shutdown, which can leave the write unpublished.
        Err(_) => return Err(registry_unavailable()),
    };
    match reloaded {
        Ok(()) => Ok(()),
        Err(ReloadError::Load(error)) => {
            tracing::error!(%error, "a registry write could not be published");
            Err(registry_unavailable())
        }
        Err(ReloadError::Gone(_)) => Err(router_unavailable()),
    }
}

/// The 204 a registry write answers once the snapshot reloads, or the reload's refusal.
pub(crate) async fn reload_or_no_content(
    reload: tokio::task::JoinHandle<Result<(), ReloadError>>,
) -> Response {
    match reload_or_refuse(reload).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(refusal) => refusal,
    }
}

/// The answer to a write that landed but that routing has not been told about. Shared, so a route that
/// publishes through something other than `reload_or_refuse` gives a console the same thing to branch on.
pub(crate) fn registry_unavailable() -> Response {
    failure_with_code(
        StatusCode::SERVICE_UNAVAILABLE,
        "registry_unavailable",
        "the registry was written but could not be reloaded, and the next successful reload publishes it",
    )
}

/// The answer of every route that finds the routing task gone, so nothing can be published to it or read from it.
pub(crate) fn router_unavailable() -> Response {
    failure(
        StatusCode::SERVICE_UNAVAILABLE,
        "the router is not available",
    )
}

pub(crate) fn store_failure(error: StoreError) -> Response {
    tracing::warn!(%error, "admin request failed in the store");
    failure(StatusCode::INTERNAL_SERVER_ERROR, "storage failure")
}

/// An account write's store refusal: the 404 where the store holds no such account, else `store_failure`.
pub(crate) fn account_write_failure(error: StoreError) -> Response {
    match error {
        StoreError::AccountNotFound(_) => failure(StatusCode::NOT_FOUND, "account not found"),
        error => store_failure(error),
    }
}

/// A pool or key write whose feature account selection the store refused, answered as an invalid body: the check
/// reads the accounts inside the write's transaction, so the route maps its two errors and reads nothing itself.
pub(crate) fn feature_account_refusal(error: StoreError) -> Response {
    match error {
        StoreError::FeatureAccountNotFound(id) => failure(
            StatusCode::BAD_REQUEST,
            &format!("feature_accounts names account {id}, which does not exist"),
        ),
        StoreError::FeatureAccountNotOauth(id) => failure(
            StatusCode::BAD_REQUEST,
            &format!("feature_accounts names account {id}, which is an API-key account"),
        ),
        error => store_failure(error),
    }
}

pub(crate) fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": message }))).into_response()
}

/// The query extractor of every admin route: the framework's own, with its rejection mapped to the route's error body
/// and status 400. The text is the failed value's name and the parser's message.
pub(crate) struct AdminQuery<T>(pub T);

impl<T, S> FromRequestParts<S> for AdminQuery<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        Query::<T>::from_request_parts(parts, state)
            .await
            .map(|Query(value)| AdminQuery(value))
            .map_err(|rejection| {
                // The rejection's own text leads with the framework's "Failed to deserialize query string", and its
                // source is the parser's message behind the value's name alone.
                let text = std::error::Error::source(&rejection)
                    .map_or_else(|| rejection.body_text(), ToString::to_string);
                failure(StatusCode::BAD_REQUEST, &text)
            })
    }
}

fn login_refusal(error: LoginError) -> Response {
    failure(error.status(), &error.to_string())
}

/// A JSON array deserializes into a struct whose members all default, so a route would answer `id is required` to
/// `[]` in place of the sentence every route gives a body that is no object. The shape is checked on the parsed value
/// before any member check, and the struct is read from the bytes, where the derive refuses a repeated member that a
/// value would keep at its last occurrence.
// The error is a rendered HTTP response, returned once per request and dropped, so boxing it would buy a
// pointer chase and nothing else.
#[allow(clippy::result_large_err)]
pub(crate) fn parse_object<T: serde::de::DeserializeOwned>(body: &Bytes) -> Result<T, Response> {
    let value: serde_json::Value = serde_json::from_slice(body)
        .map_err(|_| failure(StatusCode::BAD_REQUEST, "body must be a JSON object"))?;
    if !value.is_object() {
        return Err(failure(
            StatusCode::BAD_REQUEST,
            "body must be a JSON object",
        ));
    }
    serde_json::from_slice(body)
        .map_err(|_| failure(StatusCode::BAD_REQUEST, "body must be a JSON object"))
}

/// The reports of one member, any period: what `phoebis_routing::budget_deadline` reads, so the routes answer the
/// selector's own verdict rather than a copy of its rule.
pub(crate) fn spend_rows<'a>(
    spends: &'a [MemberSpend],
    pool_id: &str,
    account_id: &str,
) -> Vec<&'a MemberSpend> {
    spends
        .iter()
        .filter(|s| s.pool_id == pool_id && s.account_id == account_id)
        .collect()
}

/// Tells an absent field from an explicit `null`, so a `PATCH` can clear a nullable column.
pub(crate) fn double_option<'de, T: serde::Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Option<T>>, D::Error> {
    Option::<T>::deserialize(d).map(Some)
}

/// A field that is there, whatever it holds: `Option` alone folds a present `null` into an absent field.
pub(crate) fn present<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(d).map(Some)
}

/// The stamp a guardrail, key or pool edit's body names through the row's `revision`: the row's own when the body sent
/// none, refused when it is not a non-negative integer, and answered `409 stale_edit` with `stale` when it names
/// another incarnation than the row's. A token of the row's incarnation answers the stamp it carries, which the route
/// passes to the store as its fence, so a row deleted since the read answers 404 before a stale token answers 409.
// The error is a rendered HTTP response, returned once per request and dropped. Boxing it would buy a
// pointer chase and nothing else.
#[allow(clippy::result_large_err)]
pub(crate) fn fence_token(
    sent: Option<&serde_json::Value>,
    incarnation: u64,
    updated_at: i64,
    stale: &str,
) -> Result<i64, Response> {
    let Some(token) = fence_revision(sent)? else {
        return Ok(updated_at);
    };
    // What the token carries above the incarnation's floor is its stamp only when its incarnation is the row's, which
    // `answers_stamp_token` confirms for the two parts together.
    match token
        .checked_sub(stamp_token(incarnation, 0))
        .and_then(|stamp| i64::try_from(stamp).ok())
    {
        Some(stamp) if answers_stamp_token(incarnation, stamp, token) => Ok(stamp),
        _ => Err(stale_edit(stale)),
    }
}

/// The edit token an account edit's body names, or the token a limit reset's use names, `None` when it sent none,
/// refused when it is not a non-negative integer. An account edit answers 409 when it names another incarnation or
/// revision than its own read, so the store fences on the read alone.
// The error is a rendered HTTP response, returned once per request and dropped. Boxing it would buy a
// pointer chase and nothing else.
#[allow(clippy::result_large_err)]
pub(crate) fn fence_revision(sent: Option<&serde_json::Value>) -> Result<Option<u64>, Response> {
    let Some(value) = sent else {
        return Ok(None);
    };
    value.as_u64().map(Some).ok_or_else(|| {
        failure(
            StatusCode::BAD_REQUEST,
            "expected_revision is the revision the row was read at",
        )
    })
}

/// A refusal an operator console can branch on without reading the prose, in the same header slot the relay
/// puts its own codes.
pub(crate) fn failure_with_code(status: StatusCode, code: &'static str, message: &str) -> Response {
    let mut response = failure(status, message);
    response.headers_mut().insert(
        HeaderName::from_static(phoebis_relay::ERROR_CODE_HEADER),
        HeaderValue::from_static(code),
    );
    response
}

/// The 409 an edit built from a read the row has since moved past answers, under the `stale_edit` code.
pub(crate) fn stale_edit(message: &str) -> Response {
    failure_with_code(StatusCode::CONFLICT, "stale_edit", message)
}

fn set_cookie(status: StatusCode, attributes: &str) -> Response {
    let mut response = status.into_response();
    match HeaderValue::from_str(attributes) {
        Ok(value) => {
            response.headers_mut().insert(SET_COOKIE, value);
            response
        }
        // The value is built from a base64url token and fixed attributes, so this is unreachable short
        // of a bug; refusing the login beats answering with no cookie at all.
        Err(_) => failure(StatusCode::INTERNAL_SERVER_ERROR, "cookie could not be set"),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_object, same_authority, spend_rows};
    use axum::body::Bytes;
    use axum::http::StatusCode;
    use phoebis_routing::MemberSpend;
    use phoebis_store::BudgetPeriod;
    use serde::Deserialize;
    use serde_json::{json, Value};

    #[test]
    fn same_authority_names_the_requests_own_host_and_requires_https_when_asked() {
        assert!(same_authority(
            "http://localhost:8081",
            "localhost:8081",
            false
        ));
        assert!(same_authority(
            "HTTP://LocalHost:8081",
            "localhost:8081",
            false
        ));
        assert!(!same_authority(
            "http://localhost:5173",
            "localhost:8081",
            false
        ));
        assert!(!same_authority("null", "localhost:8081", false));
        assert!(!same_authority(
            "https://localhost:8081",
            "localhost",
            false
        ));
        assert!(!same_authority(
            "ftp://localhost:8081",
            "localhost:8081",
            false
        ));
        assert!(same_authority(
            "https://localhost:8081",
            "localhost:8081",
            true
        ));
        assert!(same_authority(
            "HTTPS://LocalHost:8081",
            "localhost:8081",
            true
        ));
        assert!(!same_authority(
            "http://localhost:8081",
            "localhost:8081",
            true
        ));
        assert!(!same_authority(
            "https://localhost:5173",
            "localhost:8081",
            true
        ));
    }

    #[test]
    fn spend_rows_answers_every_period_of_one_member_and_no_other() {
        let row = |account_id: &str, period| MemberSpend {
            pool_id: "main".into(),
            account_id: account_id.into(),
            period,
            period_start: 0,
            period_end: 2_678_400_000,
            spent_usd: 12.5,
            observed_at: 0,
        };
        let spends = vec![
            row("a", BudgetPeriod::Day),
            row("a", BudgetPeriod::Month),
            row("b", BudgetPeriod::Month),
        ];
        assert_eq!(
            spend_rows(&spends, "main", "a")
                .iter()
                .map(|s| s.period)
                .collect::<Vec<_>>(),
            vec![BudgetPeriod::Day, BudgetPeriod::Month],
            "both of the member's reports, whatever their period"
        );
        assert!(
            spend_rows(&spends, "other", "a").is_empty(),
            "the same account under another pool reads none"
        );
    }

    #[tokio::test]
    async fn parse_object_reads_an_object_and_refuses_an_array_a_string_and_malformed_bytes() {
        #[derive(Debug, Default, Deserialize, PartialEq)]
        #[serde(default)]
        struct Pair {
            a: u32,
            b: u32,
        }
        assert_eq!(
            parse_object::<Pair>(&Bytes::from_static(br#"{"a": 1}"#)).ok(),
            Some(Pair { a: 1, b: 0 })
        );
        for body in [&b"[]"[..], br#""x""#, b"{"] {
            let Err(response) = parse_object::<Pair>(&Bytes::copy_from_slice(body)) else {
                panic!("{} read as an object", String::from_utf8_lossy(body));
            };
            let status = response.status();
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                (status, serde_json::from_slice::<Value>(&bytes).unwrap()),
                (
                    StatusCode::BAD_REQUEST,
                    json!({"error": "body must be a JSON object"})
                ),
                "{}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[tokio::test]
    async fn parse_object_refuses_a_body_that_repeats_a_member() {
        #[derive(Debug, Default, Deserialize, PartialEq)]
        #[serde(default)]
        struct Pair {
            a: u32,
            b: u32,
        }
        let body = br#"{"a": 1, "a": 2}"#;
        let Err(response) = parse_object::<Pair>(&Bytes::from_static(body)) else {
            panic!("a repeated member read as an object");
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            (status, serde_json::from_slice::<Value>(&bytes).unwrap()),
            (
                StatusCode::BAD_REQUEST,
                json!({"error": "body must be a JSON object"})
            )
        );
    }
}
