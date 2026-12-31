//! The admission of each admin request: authentication, the origin check, the mutation log and the session cookies.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, MatchedPath, Request, State};
use axum::http::header::{
    AUTHORIZATION, CONTENT_LENGTH, COOKIE, HOST, ORIGIN, SET_COOKIE, TRANSFER_ENCODING,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use phoebis_relay::is_json;

use crate::routes::{failure, login_refusal};
use crate::session::{Authenticated, PERSISTENT_LIFE};
use crate::AdminState;

const COOKIE_NAME: &str = "phoebis_admin";

/// Only the admin API's routes need the session, so the browser sends it there alone. Page scripts cannot read it, so
/// an injected script cannot carry the token off, and a request another site starts goes without it, so a cross-site
/// page cannot use the login.
const COOKIE_ATTRIBUTES: &str = "Path=/admin; HttpOnly; SameSite=Strict";

const LOGIN_PATH: &str = "/admin/session";

/// An operator's `RUST_LOG` filter selects the mutation log by this name, which is not this module's path.
const MUTATION_LOG_TARGET: &str = "phoebis_admin::routes";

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
pub(crate) async fn gate(
    State(state): State<Arc<AdminState>>,
    mut request: Request,
    next: Next,
) -> Response {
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

fn is_mutation(method: &Method) -> bool {
    matches!(
        *method,
        Method::DELETE | Method::PATCH | Method::POST | Method::PUT
    )
}

fn is_login(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == LOGIN_PATH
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
    // The status alone does not tell a login, since a logout without a live session succeeds too.
    let accepted_login = is_login(method, path) && response.status().is_success();
    match caller {
        Some(caller) => tracing::info!(
            target: MUTATION_LOG_TARGET,
            %method, %route, status, %entity, %id, credential = %caller.credential,
            session = %caller.session_id, "admin mutation"
        ),
        None if accepted_login => tracing::info!(
            target: MUTATION_LOG_TARGET,
            %method, %route, status, %entity, %id, credential = %"none", "admin mutation"
        ),
        // At `info`, a caller without a credential could fill the default log, with an id of its own choice in each
        // line.
        None => tracing::debug!(
            target: MUTATION_LOG_TARGET,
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
    let login = is_login(method, path);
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
            let https_only = browser_tls(state, request.headers());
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
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|peer| peer.0);
        return match state.sessions.bearer(&bearer, (state.clock)(), peer) {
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
                let secure = browser_tls(state, request.headers());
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

/// Whether the browser's leg is TLS: this listener terminates TLS, or a front's word says so in the first
/// comma-separated value of `X-Forwarded-Proto`, case-insensitively `https`. A plain-HTTP forger earns a cookie its
/// browser never returns over `http://`.
pub(crate) fn browser_tls(state: &AdminState, headers: &HeaderMap) -> bool {
    state.tls
        || headers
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

pub(crate) fn presented_cookie(headers: &HeaderMap) -> Option<String> {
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
pub(crate) fn kept_cookie(token: &str, secure: bool) -> String {
    session_cookie(token, Some(PERSISTENT_LIFE.as_secs()), secure)
}

pub(crate) fn session_cookie(value: &str, max_age: Option<u64>, secure: bool) -> String {
    let mut cookie = format!("{COOKIE_NAME}={value}; {COOKIE_ATTRIBUTES}");
    if let Some(seconds) = max_age {
        cookie.push_str(&format!("; Max-Age={seconds}"));
    }
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

#[cfg(test)]
mod tests {
    use super::same_authority;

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
}
