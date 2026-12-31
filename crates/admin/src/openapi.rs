//! The OpenAPI document of the admin listener: the info block and the introduction, the tags, the bearer scheme,
//! the shared error body and responses, the captured examples, and the route that serves the document.

use std::collections::BTreeMap;

use axum::body::Bytes;
use axum::http::header::CONTENT_TYPE;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use phoebis_guardrails::{Condition, ConditionWords};
use phoebis_store::{FeatureOverride, KeyFeatureAccounts, PoolFeatureAccounts};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::openapi::example::ExampleBuilder;
use utoipa::openapi::path::ParameterIn;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::openapi::{Components, ContentBuilder, Ref, RefOr, ResponseBuilder};
use utoipa::{Modify, OpenApi, ToResponse, ToSchema};

/// Where the document is served on the admin listener, outside `/admin/` so the page loads it before a token is
/// entered.
pub(crate) const DOCUMENT_PATH: &str = "/api-reference/openapi.json";

/// The document's lead: the access rules, the shared shapes and how to read an operation. The site's pointer page
/// carries none of it, so a rule lives here once.
const INTRODUCTION: &str = r#"Every operation here lives under `/admin/` on the admin listener, behind one gate: a session cookie from `POST /admin/session`, or `Authorization: Bearer <admin secret>` on a scripted call, and an `Origin` check on every browser mutation. The operations are grouped by area, and each names its method, path, request, answer and refusals. The console uses these routes and nothing else.

## Access

Log in with `POST /admin/session` and the admin secret. The answer sets the `phoebis_admin` cookie, which every later call carries. Five failed logins in a minute refuse every login for the rest of that minute (`429 too many failed logins, try again in a minute`), and a wrong secret answers `401 secret does not match`. A session ends after 15 minutes idle or 12 hours in all. A login with `stay_logged_in` true keeps its session for 30 days from its last read, across a restart: every answer to it but its logout's sets a renewed cookie of the same 30 days, and a secret rotation or the logout of a kept login ends it, the logout ending every kept login of the install. Every `DELETE`, `PATCH`, `POST` or `PUT` that carries an `Origin` must name the request's own `Host` with it, the authority equal ignoring case, port included, and the scheme `https` where the admin listener terminates TLS or the request carries a front's `X-Forwarded-Proto: https`, `http` or `https` otherwise (`403 origin is not allowed`). One with no `Origin` is admitted, and one whose `Origin` holds a byte outside ASCII is refused with the same `403`. Behind a front that terminates TLS the front passes `Host` through and sets the header, so both headers name it and the scheme is required. Every `PATCH`, `POST` or `PUT` that carries a body must send `Content-Type: application/json` (`415 content type must be application/json`). A missing or unknown cookie answers `401 no admin session`, except on `DELETE /admin/session`, which answers its clear whatever the cookie names. Every answer carries `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` and `x-phoebis-build`, the full commit the router was built from or `unknown` for a build that had none.

A request that carries `Authorization: Bearer` with the admin secret is admitted without a cookie and without the `Origin` check. A wrong bearer answers `401 secret does not match` and counts toward the login throttle, so a throttled process answers it `429` too. A bearer on `POST /admin/session` is ignored: the login stays the cookie's door. This page's Authorization input sends the admin secret as that bearer on every call it makes and keeps it in memory alone, so the secret is gone with the tab.

## Shapes

Every error is `{"error": "<message>"}`. A `503` from a registry reload also carries the header `x-phoebis-error-code: registry_unavailable` and the message "the registry was written but could not be reloaded, and the next successful reload publishes it", a `409` from an account, guardrail, key or pool edit over a row that changed since it was read carries `x-phoebis-error-code: stale_edit`, a store failure is `500 storage failure`, and a ledger failure is `500 ledger failure`. `expected_revision` on `PATCH /admin/accounts/{id}`, `PATCH /admin/guardrails/{id}`, `PATCH /admin/keys/{id}`, `PATCH /admin/pools/{id}` and `POST /admin/accounts/{id}/limit-resets/{grant}/use` is optional: its value is the row's `revision` as the last answer carried it, on the use the `revision` of the account's `limit_resets` member. A malformed value answers `400` and a stale one `409` under `stale_edit`, on the use under `limit_reset_account_changed`, but on `PATCH /admin/keys/{id}` a pool the body names is read first, so a missing pool answers `404` ahead of both. `POST /admin/keys` reads the pool the body names right after its check for a taken id, so a missing pool answers `404` ahead of a `label` or `notes` past 256 bytes, and a taken id answers `409` ahead of a missing pool. A request without `expected_revision` fences on the route's own read. Every time is Unix milliseconds. An `id` given on creation matches `[a-z0-9][a-z0-9-]{0,63}`. A `range` parameter is `1h`, `24h`, `7d`, `30d`, or `<from>,<to>` in Unix milliseconds spanning at most 400 days. The default differs per route and each operation says which. A list of ids in a query parameter is comma-separated.

## Reading an operation

Each operation names its request (path segments, query parameters, or body fields with their bounds), its answer (the top-level keys, with an example captured from the route where one exists) and its refusals (status and message per refusal). The gate's own refusals above apply to every operation and are not repeated under each. Any other path under `/admin/` answers `404 not found`, behind the same gate: an anonymous caller sees the gate's `401` first, whatever the path, and a session that reaches the `404` learns only that nothing serves the path. The proxy listener's routes, `GET /v1/usage` among them, and the metrics listener are not part of this document.
"#;

/// The document's static half: the info block, the one relative server, the seventeen tags in the API page's area order
/// (`docs/site/api-reference.md`), the bearer requirement on every operation, and the four shared responses. The paths
/// join it in `routes::parts()`.
#[derive(OpenApi)]
#[openapi(
    info(title = "Phoebis Router admin API"),
    servers((url = "/", description = "This router's admin listener")),
    tags(
        (name = "Accounts"),
        (name = "Analytics", description = "`GET /admin/analytics/breakdown` and `/series` share `range` (default \
            `24h`), `group_by` (`account`, `all`, `classifier`, `client`, `effort`, `key`, `kind`, `model`, `pool`, \
            `request_class`, `speed`, or `user_agent`), the filters `keys`, `pools`, `accounts`, `models`, `kinds` \
            (comma-separated lists), `user_agents` (newline-separated patterns over the agent's first product token, \
            `claude-cli/2.1.286` for `claude-cli/2.1.286 (external, cli)`: `*` matches any run of characters, `?` one, \
            and a backslash quotes either, so a value with no wildcard matches in full), `user_agent_groups` \
            (newline-separated patterns. Under `group_by=user_agent` each names a group, a row falls in the first that \
            matches its agent's token, and the rest group under `other`), `clients` (newline-separated patterns over \
            the client class, the grammar and bound of `user_agents`), and `include_probes` (`true` or `false`). Both \
            also take `funding` (`billed` keeps the overage and fast rows, every row an API key account served and \
            every row a usage-based seat served, `plan` the rows a subscription window paid for and the rows of a \
            request no account served. Each row files under the funding its serving attempt had when the ledger \
            recorded it, so deleting an account, or recreating its id as the other kind, moves none of its rows. A \
            probe's cost files under the funding of the probe's own request, while a recipe's settlement, which \
            carries the probes' waste, files under the kind and the class its record carries: `billed` for an API key \
            account, `usage_based` for a usage-based seat, else `fast` for a fast recipe, else `plan`. Absent keeps \
            every row. The two subsets partition the rows). `/accounts` and `/guardrails` take `range` alone. \
            `GET /admin/analytics/budgets`, `/burn`, `/placements`, `/reconciliations`, `/refusal_categories`, \
            `/rewrites`, and `/unused_allowance`, elsewhere under this tag, take their own request shapes."),
        (name = "Attention"),
        (name = "Dashboard"),
        (name = "Guardrails", description = "A guardrail is a named list of conditions a request is checked against \
            before any account is selected, attached to pools and keys in order. `observe` records each match on the \
            request, `enforce` refuses a matching request with `403 guardrail_blocked`."),
        (name = "Keepalive"),
        (name = "Keys", description = "The secret is answered on `POST /admin/keys` and `POST /admin/keys/{id}/rotate` \
            and nowhere else. A `key_json` answer never carries the digest either."),
        (name = "Ledger"),
        (name = "Pairing", description = "Pairing is a stateful, multi-step flow: start a session, receive the upstream's \
            callback, confirm it into a committed credential. The documentation site's pairing page works the flow \
            through with `curl`."),
        (name = "Pools"),
        (name = "Pricing"),
        (name = "Requests"),
        (name = "Routing log"),
        (name = "Session"),
        (name = "Sessions", description = "Rows group by key, key generation, and session, so a key id created again \
            never merges its sessions with an earlier holder's. A row whose generation no live key holds is \
            `historical` and reads `companion` `none` with no recipe. The session of a pinned or \
            active row is the one the router keys pins by, the client's own session id. A row the companion mod \
            registered keeps the client's own session, the one the mod registered under. The row's `spend`, `day` \
            and `agent_requests` read the ledger's per-session totals over the requests the retention keeps under \
            its key, the count of its requests `spend.requests`, so Requests and Cost agree."),
        (name = "Settings"),
        (name = "System"),
    ),
    modifiers(&Bearer),
    security(("bearer" = [])),
    components(responses(StorageFailure, LedgerFailure, RouterUnavailable, RegistryUnavailable))
)]
pub(crate) struct Document;

/// The introduction and the bearer scheme, added at build: the derive takes the description from the crate's
/// manifest and the scheme's description is prose, and both belong beside the text they describe.
pub(crate) struct Bearer;

impl Modify for Bearer {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        openapi.info.description = Some(INTRODUCTION.to_string());
        // The derive fills the license from the crate's manifest too, and the info block names none: the product's
        // license is the repository's, and the page is not public.
        openapi.info.license = None;
        openapi.components.get_or_insert_with(Components::new).add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .description(Some(
                        "The admin secret, as `Authorization: Bearer <secret>`. A wrong secret counts toward the \
                         login throttle, and a bearer request skips the Origin check.",
                    ))
                    .build(),
            ),
        );
    }
}

/// Every refusal's body.
// Declared for the document alone, since the handler builds the answer by hand.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ErrorBody {
    /// The message, as the refusal spells it.
    #[schema(example = "no admin session")]
    pub error: String,
}

/// The line each operation that reads a query names under its `400`: the query extractor's refusals, answered before
/// the handler reads a value.
const QUERY_REFUSAL: &str = "A value its parameter's type does not read answers `{name}: {message}`, the parser's \
     message behind the parameter's name, and a parameter sent twice answers the parser's message, which names it.";

/// `QUERY_REFUSAL` under the `400` of every operation that reads a query, since each reads it through `AdminQuery`: a
/// blank line and the line after the `400` the operation declares, or a `400` of the line alone where it declares none,
/// its example the `duplicate field` refusal of its first query parameter.
pub(crate) struct QueryRefusals;

impl Modify for QueryRefusals {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        for item in openapi.paths.paths.values_mut() {
            let operations = [
                &mut item.get,
                &mut item.put,
                &mut item.post,
                &mut item.delete,
                &mut item.options,
                &mut item.head,
                &mut item.patch,
                &mut item.trace,
            ];
            for operation in operations.into_iter().flatten() {
                let Some(first) = operation.parameters.iter().flatten().find_map(|p| match p {
                    RefOr::T(p) if p.parameter_in == ParameterIn::Query => Some(p.name.clone()),
                    _ => None,
                }) else {
                    continue;
                };
                match operation.responses.responses.get_mut("400") {
                    Some(RefOr::T(response)) => {
                        response.description =
                            format!("{}\n\n{QUERY_REFUSAL}", response.description);
                    }
                    Some(RefOr::Ref(_)) => {
                        panic!("an operation that reads a query declares its 400 by reference")
                    }
                    None => {
                        let example =
                            serde_json::json!({"error": format!("duplicate field `{first}`")});
                        let content = ContentBuilder::new()
                            .schema(Some(Ref::from_schema_name("ErrorBody")))
                            .example(Some(example))
                            .build();
                        operation.responses.responses.insert(
                            "400".to_string(),
                            RefOr::T(
                                ResponseBuilder::new()
                                    .description(QUERY_REFUSAL)
                                    .content("application/json", content)
                                    .build(),
                            ),
                        );
                    }
                }
            }
        }
    }
}

/// The schema of a query parameter that takes one word of a `text_enum!` type: a string whose `enum` is the type's
/// `WORDS`.
// A member names its marker as `value_type = Option<...>` with `inline`, since `schema_with` drops the member's doc
// comment from the parameter, and the `Option` keeps the parameter optional, and `inline` writes the schema into the
// parameter, since no component holds a marker.
macro_rules! word_schemas {
    ($($marker:ident => $words:ty),* $(,)?) => {$(
        pub(crate) struct $marker;

        impl utoipa::PartialSchema for $marker {
            fn schema() -> RefOr<utoipa::openapi::schema::Schema> {
                utoipa::openapi::schema::ObjectBuilder::new()
                    .schema_type(utoipa::openapi::schema::Type::String)
                    .enum_values(Some(<$words>::WORDS.iter().copied()))
                    .into()
            }
        }

        impl ToSchema for $marker {}
    )*};
}
word_schemas!(
    BurnGroupByWords => crate::analytics::BurnGroupBy,
    DirectionWords => phoebis_ledger::Direction,
    FundingFilterWords => phoebis_ledger::FundingFilter,
    GroupByWords => phoebis_ledger::GroupBy,
    RequestOrderWords => phoebis_ledger::RequestOrder,
);

// Macros, since a `400`'s description joins them through `concat!`, which takes literals and no `const`.

/// The lead of each `400` of an operation that reads a `range`: `phoebis_ledger::parse_range`'s refusals.
macro_rules! range_refusal {
    () => {
        "For a bad `range`:\n- `range is 1h, 24h, 7d, 30d, or <from>,<to> in Unix milliseconds`\n- `from is not a number`\n- `to is not a number`\n- `from must be before to`\n- `to is past the ledger's lifetime`\n- `a custom range spans at most 400 days`"
    };
}
pub(crate) use range_refusal;

/// The ledger's refusal of a range whose buckets a chart cannot carry, named by each bucketed read's `400`.
macro_rules! chart_refusal {
    () => {
        "For a range the chart cannot carry, the ledger's own message: `the range needs {count} points, and the most a chart carries is 10000`."
    };
}
pub(crate) use chart_refusal;

/// The line of the first refusal of `parse_object`.
macro_rules! not_an_object_refusal {
    () => {
        "- `body must be a JSON object`: a body that is no JSON or no object"
    };
}
pub(crate) use not_an_object_refusal;

/// The line of the second refusal of `parse_object`, for a body that can hold a list of objects, whose entry can lack a
/// required field. An operation with another body writes a line of its own.
macro_rules! wrong_member_refusal {
    () => {
        "- `body holds a member this route does not take, or a value of another type`: an unknown or a repeated field in the body, a list entry that lacks a required field, or a value past its field's type"
    };
}
pub(crate) use wrong_member_refusal;

/// The bound of the three pattern lists, named by each `400` of an operation that reads all three.
macro_rules! patterns_refusal {
    () => {
        "`patterns are at most 256 characters, at most 32 of them`, for `user_agents`, `user_agent_groups` or `clients`"
    };
}
pub(crate) use patterns_refusal;

/// `500 storage failure`: the store failed the read or the write, or a create lost the race for its id.
// Declared for the document alone, since the handler builds the answer by hand.
#[expect(dead_code)]
#[derive(ToResponse)]
#[response(example = json!({"error": "storage failure"}))]
pub(crate) struct StorageFailure(ErrorBody);

/// `500 ledger failure`: the ledger could not answer the read.
// Declared for the document alone, since the handler builds the answer by hand.
#[expect(dead_code)]
#[derive(ToResponse)]
#[response(example = json!({"error": "ledger failure"}))]
pub(crate) struct LedgerFailure(ErrorBody);

/// `503 the router is not available`: the routing task is gone, so nothing can be published or read from it.
// Declared for the document alone, since the handler builds the answer by hand.
#[expect(dead_code)]
#[derive(ToResponse)]
#[response(example = json!({"error": "the router is not available"}))]
pub(crate) struct RouterUnavailable(ErrorBody);

/// `503`, one of two messages. `the registry was written but could not be reloaded, and the next successful reload
/// publishes it`, with the header: the row is already written, and until that reload the router still
/// authenticates and routes by the old registry. `the router is not available`, with no header: the routing task is
/// gone, so nothing can be published.
// Declared for the document alone, since the handler builds the answer by hand.
#[expect(dead_code)]
#[derive(ToResponse)]
#[response(
    example = json!({"error": "the registry was written but could not be reloaded, and the next successful reload publishes it"}),
    headers(("x-phoebis-error-code" = String, description = "`registry_unavailable`: the write landed and routing has not been told"))
)]
pub(crate) struct RegistryUnavailable(ErrorBody);

// Declared for the document alone, since the route answers the session engine's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct AgentCountsView {
    pub busy: u64,
    pub idle: u64,
    pub parked: u64,
}

/// The probe counts by outcome.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbeCountsView {
    pub failed: u64,
    pub held: u64,
    pub ok: u64,
    /// The plan-funded answered probes, a part of `ok`, so a reader tells a zero plan saving from an unavailable
    /// price.
    pub plan_ok: u64,
    pub skipped: u64,
    /// The probes of `failed` that the router refused with no attempt, 0 for an hour folded before the count existed.
    pub unsent_failed: u64,
}

/// An agent's recipe. `probes_today` and `credited_today` count from midnight UTC and read 0 on a day that has
/// neither yet.
// Declared for the document alone, since the route answers the session engine's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RecipeViewSchema {
    /// The pinned account. Under `pin_moved` it still names the account the recipe was last answered on, whatever the
    /// pin names now. It is null while the recipe names no such account: from the agent's first request until a
    /// selection of one of its requests reaches the engine, and again on a record restored from before agents carried
    /// an incarnation, until the selection of a request that completes. A request that fails or is canceled behind its
    /// selection puts back the recipe that its arrival set aside, with the null, and sends no probe. A line that no
    /// selection reached, as one whose first request was refused at its arrival or ended ahead of its selection, keeps
    /// null.
    pub account_id: Option<String>,
    pub agent_id: String,
    /// The agent's lifecycle word: `busy`, `idle`, `parked`, `registered`, `released` or `unknown`, where
    /// `registered` is a record busy awaiting a real request since the mod registered it or started it again.
    /// An agent that the mod last reported busy reads `unknown` once its session's lease has run out with no report.
    #[schema(example = "busy")]
    pub agent_state: String,
    /// The engine's own reason, shown beside the state (the keepalive page's five states).
    pub cause: String,
    pub credited_today: u64,
    pub deadline: Option<i64>,
    pub key_id: String,
    /// The guard's verdict on the last request the agent observed, null before the first one.
    pub last_guard: Option<String>,
    pub last_probe_at: Option<i64>,
    pub last_request_at: Option<i64>,
    pub model: String,
    pub next_probe_at: Option<i64>,
    /// `background`, `both` or `scheduled`, null off a park.
    #[schema(example = "background")]
    pub park_kind: Option<String>,
    pub pool_id: String,
    pub probes_today: u64,
    pub session_id: String,
    /// `retained`, `held`, `paused`, `not_retained` or `ended`.
    #[schema(example = "retained")]
    pub state: String,
    /// The cache TTL that the engine measured for the agent, in seconds. 0 while it holds none: from the agent's first
    /// request until an answer with cache evidence arms its recipe, and again from the selection of a turn that the
    /// agent's observation follows, on an account that the router holds and that is another holder than the recipe's
    /// (another account, or the same account created again under its id), until the next such answer. A request that
    /// fails or is canceled behind such a selection puts back the recipe that its arrival set aside, where that
    /// recipe's cache entry has not run out, with the TTL that the recipe held. A line whose recipe never armed, as one
    /// whose first request was refused at its arrival, keeps 0.
    pub ttl_seconds: i64,
    pub wake_at: Option<i64>,
}

/// One entry of a model rule list: the pattern, checked as the routing page's model rules say, and whether it
/// denies the models it matches.
// Declared for the document alone, since the route answers the store's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelRuleView {
    pub pattern: String,
    pub not: bool,
}

/// Per claude.ai feature, the id of the account its calls act under, or null for none.
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FeatureAccountIdsView {
    pub artifacts: Option<String>,
    pub connectors: Option<String>,
}

impl From<&PoolFeatureAccounts> for FeatureAccountIdsView {
    fn from(accounts: &PoolFeatureAccounts) -> FeatureAccountIdsView {
        FeatureAccountIdsView {
            artifacts: accounts.artifacts.clone(),
            connectors: accounts.connectors.clone(),
        }
    }
}

/// A key's value for one claude.ai feature.
#[derive(Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyFeatureAccountView {
    /// `account`, `inherit` or `none`.
    #[schema(example = "inherit")]
    pub mode: String,
    /// The account's id under `account`, null under each other mode.
    pub account_id: Option<String>,
}

impl From<&FeatureOverride> for KeyFeatureAccountView {
    fn from(value: &FeatureOverride) -> KeyFeatureAccountView {
        KeyFeatureAccountView {
            mode: value.mode().to_string(),
            account_id: value.account_id().map(String::from),
        }
    }
}

/// A key's value for each claude.ai feature.
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyFeatureAccountsView {
    pub artifacts: KeyFeatureAccountView,
    pub connectors: KeyFeatureAccountView,
}

impl From<&KeyFeatureAccounts> for KeyFeatureAccountsView {
    fn from(accounts: &KeyFeatureAccounts) -> KeyFeatureAccountsView {
        KeyFeatureAccountsView {
            artifacts: (&accounts.artifacts).into(),
            connectors: (&accounts.connectors).into(),
        }
    }
}

/// One condition of a guardrail, every member a string, so an unknown word is refused with its reason. `name` is the
/// `header` subject's, `path` the `body` subject's, `selector` the `message` subject's, and `value` the `equals`,
/// `gt`, `lt` and `matches` operators'.
#[derive(Clone, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConditionView {
    /// `agent_type`, `body`, `client`, `header`, `kind`, `message`, `model`, `request_class`, or `user_agent`.
    #[schema(example = "request_class")]
    pub subject: String,
    /// `absent`, `equals`, `gt`, `lt`, `matches`, or `present`, as the subject allows.
    #[schema(example = "equals")]
    pub operator: String,
    /// The text `equals` compares, the number `gt` and `lt` compare against, or the pattern `matches` searches for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub value: Option<String>,
    /// The header's name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub name: Option<String>,
    /// A member name followed by `.member`, `[n]`, `[-n]` or `[*]` segments, at most 256 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub path: Option<String>,
    /// `any`, `any_assistant`, `any_user`, `first_user`, `last`, `last_assistant`, or `last_user`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false, example = "last_user")]
    pub selector: Option<String>,
}

impl From<&ConditionView> for ConditionWords {
    fn from(view: &ConditionView) -> ConditionWords {
        ConditionWords {
            subject: view.subject.clone(),
            operator: view.operator.clone(),
            value: view.value.clone(),
            name: view.name.clone(),
            path: view.path.clone(),
            selector: view.selector.clone(),
        }
    }
}

impl From<&Condition> for ConditionView {
    fn from(condition: &Condition) -> ConditionView {
        let words = condition.words();
        ConditionView {
            subject: words.subject,
            operator: words.operator,
            value: words.value,
            name: words.name,
            path: words.path,
            selector: words.selector,
        }
    }
}

// Declared for the document alone, since the route answers the session engine's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeepalivePolicyView {
    pub enabled: bool,
    /// The idle window of the main conversation, taken as set, above the recipe's break-even too. 0 resolves to the
    /// break-even.
    pub max_idle_seconds: u64,
    /// How long a park on a background command or a subagent is probed, and how long a busy subagent is probed from
    /// its last real request. Null is the recipe's break-even.
    pub max_parked_seconds: Option<u64>,
    /// A park on a scheduled wakeup is probed while the wake is at most this far away. Null is the recipe's
    /// break-even.
    pub scheduled_horizon_seconds: Option<u64>,
}

// Declared for the document alone, since the route answers the session engine's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ResolvedCeilingsView {
    pub break_even_seconds: RangeView,
    pub horizon_seconds: RangeView,
    pub idle_seconds: RangeView,
    pub idle_share: RangeView,
    pub parked_seconds: RangeView,
}

// Declared for the document alone, since the route answers the session engine's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RangeView {
    pub min: f64,
    pub max: f64,
}

// Declared for the document alone, since the route answers the relay's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CacheTtlPolicyView {
    pub enabled: bool,
    /// Whether the rewrite adds a top-level `cache_control` to a body that carries no marker.
    pub inject_when_absent: bool,
    /// The rules while a write costs money: an API key account, or a subscription account in overage.
    pub metered: TtlRulesView,
    pub plan: TtlRulesView,
}

/// One rule set: the TTL by branch, with per-model overrides.
// Declared for the document alone, since the route answers the relay's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TtlRulesView {
    /// `5m` or `1h`.
    #[schema(example = "5m")]
    pub main: String,
    /// Per-model overrides on the canonical model id. A model absent here takes `main` and `subagent`.
    pub models: Vec<ModelTtlView>,
    /// `5m` or `1h`.
    #[schema(example = "5m")]
    pub subagent: String,
}

// Declared for the document alone, since the route answers the relay's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelTtlView {
    /// `5m` or `1h`.
    #[schema(example = "5m")]
    pub main: String,
    pub model: String,
    /// `5m` or `1h`.
    #[schema(example = "5m")]
    pub subagent: String,
}

/// One bucket of a pool's traffic.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TrafficBucketView {
    pub at: i64,
    pub requests: u64,
    pub failed: u64,
    pub tokens: u64,
    /// The estimated cost in dollars, a billed probe's among them, though `requests`, `failed` and `tokens` leave the
    /// probes out.
    pub cost_usd: f64,
    /// The dollars of the billed rows alone (fast mode, overage, API key accounts and usage-based seats), a part of
    /// `cost_usd`, a billed probe's among them.
    pub billed_usd: f64,
    /// The plan-funded rows as the Pro-week figure, null where a row priced nothing.
    pub equivalent: Option<f64>,
}

/// One model's list prices, each cell per million tokens.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelRowView {
    pub input: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
    pub output: f64,
    /// The fast-mode cells under the same five names, on a model that serves fast mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub fast: Option<ModelPriceView>,
    /// The threshold `over` in tokens and the five cells under the same names, on a model priced by prompt length.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub long_context: Option<LongContextView>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelPriceView {
    pub input: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
    pub output: f64,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LongContextView {
    /// The prompt length in tokens past which the five cells apply.
    pub over: u64,
    pub input: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
    pub cache_read: f64,
    pub output: f64,
}

/// Every key of the subscription cost model but `unit`, which the envelope carries once.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SubscriptionCostsView {
    /// The revision's `effective` as its file wrote it, a date `YYYY-MM-DD` or an instant `YYYY-MM-DDTHH:MM:SSZ`.
    pub effective: String,
    /// Keyed by the tier the account's profile reports.
    pub capacity: BTreeMap<String, CapacityView>,
    pub peak: PeakView,
    pub type_multiplier: TypeMultiplierView,
    /// Units per plain input token, keyed by undated model id. A model without a weight, or of no model tier, prices
    /// nothing.
    pub model_weight: BTreeMap<String, Option<f64>>,
    pub model_windows: BTreeMap<String, ModelWindowView>,
    pub overrides: BTreeMap<String, OverrideView>,
    /// The model tiers in display order.
    pub tier_order: Vec<String>,
    /// Undated model id to the name of its model tier in `tier_order`.
    pub model_tier: BTreeMap<String, String>,
    /// Keyed by the regime's name, each listing the entrypoints it prices and the capacity rows and band factor it
    /// sets for them.
    pub regimes: BTreeMap<String, RegimeView>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct UnitView {
    pub tier: String,
    pub window: String,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CapacityView {
    pub five_hour: Option<f64>,
    pub seven_day: Option<f64>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PeakView {
    pub capacity_factor: PerWindowView,
    pub from_hour: u8,
    pub to_hour: u8,
    pub weekdays: bool,
    pub zone: String,
}

/// The peak's factor on each shared window, both always set.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PerWindowView {
    pub five_hour: f64,
    pub seven_day: f64,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypeMultiplierView {
    pub cache_read: f64,
    pub cache_write_1h: f64,
    pub cache_write_5m: f64,
    pub input: f64,
    pub output: f64,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelWindowView {
    pub capacity_factor: f64,
    pub of: String,
}

/// A regime: the entrypoints it prices, and the capacity rows and band factor it sets in place of the base ones. A
/// tier it leaves out prices at the base row.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegimeView {
    pub entrypoints: Vec<String>,
    /// Keyed by the tier the account's profile reports.
    pub capacity: BTreeMap<String, CapacityView>,
    pub peak: RegimePeakView,
}

/// The band factor a regime sets on each shared window, read inside the base band's hours.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct RegimePeakView {
    pub capacity_factor: PerWindowView,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct OverrideView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub type_multiplier: Option<TypeOverrideView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub weight_by_window: Option<BTreeMap<String, f64>>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TypeOverrideView {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub cache_read: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub cache_write_1h: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub cache_write_5m: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub input: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub output: Option<f64>,
}

/// One group of the breakdown.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct BreakdownRow {
    /// Under `group_by=key` the key's id for the key that holds it now and `<id>@<generation>` for rows an earlier
    /// key filed under the same id, the generation being that key's `created_at`. Under `group_by=effort` the
    /// request's effort as the drawer shows it (the last per-turn control entry's level, else the top-level
    /// `output_config.effort`), `none` for a request that asked for none, or `other` for a level the API does not
    /// name. Under `group_by=user_agent` the agent's first product token cut to 64 bytes, `other` for an agent
    /// without one, and `-` for a request that sent none. Under `group_by=client` the request's client class, `-`
    /// for a row folded before the class was recorded. Under `group_by=speed` the speed the attempts' answers
    /// reported, `fast` or `standard`, `standard` for an answer that named none whatever the request asked for. A
    /// request no attempt answered files under the speed its last attempt reported, else under `fast` when it asked
    /// for `fast` and under `standard` otherwise.
    pub key: String,
    /// Under `group_by=key` an earlier holder's rows read `<id> (deleted)` whatever the generation, the creation
    /// instant being `key_created_at`'s to format. Under `group_by=model` the empty key, the requests the router
    /// rejected before routing, reads `no model`. Under `group_by=client` the `-` row reads `unattributed`. Under
    /// `group_by=classifier` the `-` row reads `none`.
    pub label: String,
    /// The key's id under `group_by=key`. Absent for another dimension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
    pub key_id: Option<String>,
    /// An earlier holder's `created_at` in Unix milliseconds, 0 for a generation with no creation time. The label
    /// carries no instant, so a reader formats this one in its own zone. Absent for the key that holds the id now and
    /// for another dimension.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(nullable = false)]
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
    /// whose body marked no cache breakpoint and read and wrote nothing. The second part is 0 for the hours the router
    /// folded before it kept the body's marker.
    pub uncacheable: u64,
    pub expired_between_turns: u64,
    pub tokens: TokenSplitView,
    pub cost: CostSplitView,
    /// The estimated cost in dollars of the rows `requests` counts, and of each billed probe whatever `include_probes`
    /// says.
    pub cost_usd: f64,
    /// By error code.
    pub errors: BTreeMap<String, u64>,
    /// The refused requests of the group, the sum of `refusals`, not in `requests`.
    pub refused: u64,
    /// The refused requests of the group by error code.
    pub refusals: BTreeMap<String, u64>,
    pub cache_miss_reasons: BTreeMap<String, u64>,
    /// Per miss reason, the requests under it whose serving attempt read 90 % or more of its prompt from the cache,
    /// the prompt being the cache read, both cache writes and the uncached input. A reason with none is left out, and
    /// an hour whose requests the ledger no longer held when the router first split the hits off counts none.
    pub cache_miss_reason_hits: BTreeMap<String, u64>,
    /// The requests per key of the blocks their serving attempt's answer dropped, a key being `<type>.<reason>` in the
    /// upstream's two words, `other` for a word past 64 bytes. A request counts once under each key it listed, whatever
    /// the number of blocks. Empty for the hours the router folded before it counted the blocks.
    pub input_transformations: BTreeMap<String, u64>,
    /// The moved requests whose serving attempt's answer dropped a block under the reason `end_user_binding_mismatch`
    /// or `organization_binding_mismatch`.
    pub input_transformations_moved: u64,
    /// The requests whose serving attempt's answer listed no dropped block.
    pub input_transformations_none: u64,
    /// The requests whose serving attempt's answer carried the member that lists its dropped blocks, whatever it
    /// listed. 0 for an hour whose requests the ledger no longer held when the router first kept the count.
    pub input_transformations_reported: u64,
    pub histograms: HistogramsView,
    pub percentiles: PercentilesView,
    pub kept_warm: KeptWarmView,
    /// `ok`, `plan_ok`, `failed`, `unsent_failed`, `held`, and `skipped`, where `unsent_failed` counts the probes of
    /// `failed` that the router refused with no attempt, and `held` the probes the router refused with
    /// `503 ledger_behind` while its ledger caught up, outside `failed`, the row's `requests` and its error codes.
    pub probes: ProbeCountsView,
    pub probe_cost_usd: f64,
    pub wasted_probes: u64,
    pub wasted_probe_usd: f64,
    pub wasted_probe_reasons: BTreeMap<String, u64>,
    /// Where each group holds one account's rows, under `group_by=account` or with an `accounts` filter naming
    /// exactly one account, a subscription account's plan-funded rows priced at their hour under the account tier
    /// each row recorded when it landed and summed, keyed by the account's window ids (`five_hour`, `seven_day` and
    /// the model's own week where the model has one), the probe rows joining under the `include_probes` rule, and a
    /// window absent where a row could not be priced on it. Null for a group whose rows recorded no tier (an API key
    /// account's group, a subscription account whose profile was not yet read), and under every grouping but
    /// `account` without such a filter, since shares of different accounts' windows do not add. Bounded by the
    /// account's shared window set as the router holds it now: a shared window the set lacks is absent from the map,
    /// the model's own week staying.
    pub cost_shares: Option<BTreeMap<String, f64>>,
    /// The plan-funded requests the shares and the equivalent were summed over, under every grouping.
    pub plan_requests: u64,
    /// The plan-funded output tokens the shares and the equivalent were summed over, under every grouping.
    pub plan_output_tokens: u64,
    /// The part of `plan_requests` that no account served, which a figure per request leaves out.
    pub unserved_requests: u64,
    /// The plan-funded rows as the Pro-week figure, whatever tier served them, summed under every grouping, the probe
    /// rows joining under the `include_probes` rule: null where a plan-funded row with tokens priced nothing, a model
    /// without a weight, and 0 for a group with no plan-funded row.
    pub cost_equivalent: Option<f64>,
    /// The plan-funded rows' cache reads and writes in the Pro-week figure, null as `cost_equivalent` is.
    pub cache_equivalent: Option<CacheEquivalentView>,
    /// The plan-funded probe rows and their wasted counts in the Pro-week figure, the probe rows always joining, null
    /// where one of them priced nothing.
    pub probe_equivalent: Option<ProbeEquivalentView>,
    /// The kept-warm requests' saving, gross of the probes: the write each count avoided at its TTL's rate less the
    /// read it paid, summed over the group's rows.
    pub saving_usd: f64,
    /// The saving in the Pro-week figure, under every grouping, null where a kept-warm count priced nothing.
    pub saving_equivalent: Option<f64>,
    /// The dollars of the billed rows alone (fast mode, overage, API key accounts and usage-based seats), a part of
    /// `cost_usd`, a billed probe's among them whatever `include_probes` says.
    pub billed_usd: f64,
    /// `billed_usd` by token kind, with the fee of the web searches beside them.
    pub billed: CostSplitView,
    /// The plan-funded rows' Pro-week figure by token kind, null where a row priced nothing. `input`, `cache_read`,
    /// `cache_write` and `output` sum to `cost_equivalent`, and `cache_write_5m`, `cache_write_1h` and `thinking` are
    /// shares of `cache_write` and of `output`.
    pub equivalent_split: Option<BTreeMap<String, f64>>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TokenSplitView {
    pub cache_read: u64,
    pub cache_write_1h: u64,
    pub cache_write_5m: u64,
    pub output: u64,
    /// The share of `output` spent thinking.
    pub thinking: u64,
    pub uncached_input: u64,
    /// Server-tool calls.
    pub web_fetch: u64,
    /// Server-tool calls.
    pub web_search: u64,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CostSplitView {
    pub cache_read: f64,
    pub cache_write: f64,
    /// The one-hour write's share of `cache_write`.
    pub cache_write_1h: f64,
    /// The 5-minute write's share of `cache_write`.
    pub cache_write_5m: f64,
    pub input: f64,
    pub output: f64,
    /// The share of `output` that the thinking tokens cost.
    pub thinking: f64,
    /// The fee of the row's web searches in dollars.
    pub web_search: f64,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HistogramsView {
    pub duration_ms: Vec<u64>,
    pub output_tps: Vec<u64>,
    pub ttfb_ms: Vec<u64>,
    pub ttft_ms: Vec<u64>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuartetView {
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p95: Option<f64>,
    pub p99: Option<f64>,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct PercentilesView {
    pub duration_ms: QuartetView,
    pub output_tps: QuartetView,
    pub ttfb_ms: QuartetView,
    pub ttft_ms: QuartetView,
}

// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeptWarmView {
    pub requests: u64,
    /// The kept-warm requests' cache reads booked under any TTL but an hour.
    pub tokens_5m: u64,
    /// The kept-warm requests' cache reads booked under an hour's TTL.
    pub tokens_1h: u64,
    /// The plan-funded kept-warm requests, a part of `requests`, so a reader tells an unpriced plan-funded credit from
    /// billed ones.
    pub plan_requests: u64,
    /// Their cache reads, a part of `tokens_5m`.
    pub plan_tokens_5m: u64,
    /// Their cache reads, a part of `tokens_1h`.
    pub plan_tokens_1h: u64,
}

/// The read and write halves of a group's cache in the Pro-week figure.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct CacheEquivalentView {
    pub read: f64,
    pub write: f64,
}

/// The probe rows in the Pro-week figure and the wasted probes' own counts priced in it, 0 where none was wasted.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProbeEquivalentView {
    pub cost: f64,
    pub wasted: f64,
}

/// One bucket of the series: the groups of the bucket, each a breakdown row.
// Declared for the document alone, since the route answers the ledger's own type.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct SeriesPointView {
    pub at: i64,
    pub groups: Vec<BreakdownRow>,
}

/// One hour of the dashboard's day: the 24 whole hours before the current hour and the current hour so far.
#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct HourPointView {
    pub at: i64,
    /// The dollars of the hour's billed rows alone (fast mode, overage, API key accounts and usage-based seats), a
    /// part of `cost`, a billed probe's among them.
    pub billed: f64,
    /// The hour's estimated cost in dollars, a billed probe's among them, though `errors`, `requests` and `tokens`
    /// leave the probes out.
    pub cost: f64,
    /// The hour's plan-funded rows as the Pro-week figure, whatever tier served them, null where a row priced nothing.
    pub equivalent: Option<f64>,
    pub errors: u64,
    pub refused: u64,
    pub requests: u64,
    pub tokens: u64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct FastCells {
    pub input_per_m: f64,
    pub cache_write_5m_per_m: f64,
    pub cache_write_1h_per_m: f64,
    pub cache_read_per_m: f64,
    pub output_per_m: f64,
}

#[derive(Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct LongContextCells {
    /// The prompt length in tokens past which the five cells apply.
    pub over: u64,
    pub input_per_m: f64,
    pub cache_write_5m_per_m: f64,
    pub cache_write_1h_per_m: f64,
    pub cache_read_per_m: f64,
    pub output_per_m: f64,
}

macro_rules! fixture {
    ($name:literal, $status:literal) => {
        (
            $name,
            $status,
            include_str!(concat!("../../../web/test/fixtures/", $name, ".json")),
        )
    };
}

/// The fixture files the document carries as examples: the file stem, the status each is the example of, and the
/// file, embedded so the document carries what the route answered. `bound_refusals.json` (the bound probes) and
/// `test_tables.json` (no route) attach to nothing and are not listed.
const FIXTURES: &[(&str, &str, &str)] = &[
    fixture!("session", "200"),
    fixture!("accounts", "200"),
    fixture!("account", "200"),
    fixture!("account_catalog", "200"),
    fixture!("account_catalog_failed", "200"),
    fixture!("account_catalog_limits", "200"),
    fixture!("account_limit_reset_use", "200"),
    fixture!("account_limit_reset_refused", "200"),
    fixture!("account_limit_resets", "200"),
    fixture!("account_limit_resets_held", "200"),
    fixture!("account_quota", "200"),
    fixture!("account_usage", "200"),
    fixture!("account_usage_held", "200"),
    fixture!("account_usage_unread", "200"),
    fixture!("analytics_accounts", "200"),
    fixture!("analytics_breakdown", "200"),
    fixture!("analytics_breakdown_accounts", "200"),
    fixture!("analytics_breakdown_speed", "200"),
    fixture!("analytics_budgets", "200"),
    fixture!("analytics_burn", "200"),
    fixture!("analytics_guardrails", "200"),
    fixture!("analytics_placements", "200"),
    fixture!("analytics_reconciliations", "200"),
    fixture!("analytics_refusal_categories", "200"),
    fixture!("analytics_rewrites", "200"),
    fixture!("analytics_series", "200"),
    fixture!("analytics_series_accounts", "200"),
    fixture!("analytics_unused_allowance", "200"),
    fixture!("attention", "200"),
    fixture!("dashboard", "200"),
    fixture!("dashboard_priced", "200"),
    fixture!("guardrails", "200"),
    fixture!("guardrail_created", "201"),
    fixture!("guardrail_presets", "200"),
    fixture!("guardrail_show", "200"),
    fixture!("guardrail_test", "200"),
    fixture!("guardrail_test_key", "200"),
    fixture!("keepalive_overview", "200"),
    fixture!("keepalive_recipes", "200"),
    fixture!("keys", "200"),
    fixture!("key_created", "201"),
    fixture!("key_created_full", "201"),
    fixture!("key_rotated", "200"),
    fixture!("key_models", "200"),
    fixture!("replay", "200"),
    fixture!("replay_held", "503"),
    fixture!("pairing_started", "201"),
    fixture!("oauth_session", "200"),
    fixture!("pools", "200"),
    fixture!("pool_traffic", "200"),
    fixture!("pool_pins", "200"),
    fixture!("pricing", "200"),
    fixture!("feature_calls", "200"),
    fixture!("feature_calls_page", "200"),
    fixture!("requests", "200"),
    fixture!("requests_page", "200"),
    fixture!("request", "200"),
    fixture!("request_bodies", "200"),
    fixture!("decision", "200"),
    fixture!("decision_pick", "200"),
    fixture!("decision_refused", "200"),
    fixture!("routing_log", "200"),
    fixture!("routing_log_request", "200"),
    fixture!("sessions", "200"),
    fixture!("sessions_costs", "200"),
    fixture!("settings", "200"),
    fixture!("system", "200"),
];

/// The bodies the fixtures capture for one answer, each with its file stem.
type Bodies = Vec<(&'static str, Value)>;

/// The captured answers onto their operations, once the paths are registered: a fixture names its route, the
/// route's path pattern names the operation, and several fixtures on one answer become named examples by stem.
pub(crate) struct Examples;

impl Modify for Examples {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let mut by_answer: BTreeMap<(String, String, &str), Bodies> = BTreeMap::new();
        for (name, status, text) in FIXTURES {
            let file: Value =
                serde_json::from_str(text).unwrap_or_else(|e| panic!("{name}.json: {e}"));
            let route = file["route"]
                .as_str()
                .unwrap_or_else(|| panic!("{name}.json names no route"));
            let (method, path) = route
                .split_once(' ')
                .unwrap_or_else(|| panic!("{name}.json: {route}"));
            let path = path.split('?').next().unwrap_or(path);
            let pattern = openapi
                .paths
                .paths
                .keys()
                .find(|pattern| matches(pattern, path))
                .unwrap_or_else(|| panic!("{name}.json: no operation at {route}"))
                .clone();
            by_answer
                .entry((pattern, method.to_string(), status))
                .or_default()
                .push((name, file["body"].clone()));
        }
        for ((pattern, method, status), bodies) in by_answer {
            let item = openapi
                .paths
                .paths
                .get_mut(&pattern)
                .expect("the pattern was found above");
            let operation = match method.as_str() {
                "GET" => item.get.as_mut(),
                "POST" => item.post.as_mut(),
                "PATCH" => item.patch.as_mut(),
                "PUT" => item.put.as_mut(),
                "DELETE" => item.delete.as_mut(),
                _ => None,
            }
            .unwrap_or_else(|| panic!("no {method} at {pattern}"));
            let response = match operation.responses.responses.get_mut(status) {
                Some(RefOr::T(response)) => response,
                _ => panic!("{method} {pattern} declares no {status} response of its own"),
            };
            let content = match response.content.get_mut("application/json") {
                Some(RefOr::T(content)) => content,
                _ => panic!("{method} {pattern} {status} declares no JSON body"),
            };
            if let [(_, body)] = bodies.as_slice() {
                content.example = Some(body.clone());
            } else {
                for (name, body) in bodies {
                    content.examples.insert(
                        name.to_string(),
                        RefOr::T(ExampleBuilder::new().value(Some(body)).build()),
                    );
                }
            }
        }
    }
}

/// Whether a captured path is an instance of a document path: segment by segment, a `{...}` segment taking any one.
fn matches(pattern: &str, path: &str) -> bool {
    let (mut p, mut q) = (pattern.split('/'), path.split('/'));
    loop {
        match (p.next(), q.next()) {
            (None, None) => return true,
            (Some(a), Some(b))
                if a == b || (a.starts_with('{') && a.ends_with('}') && !b.is_empty()) => {}
            _ => return false,
        }
    }
}

/// The header naming the commit the binary was built from on every admin answer.
pub(crate) const BUILD_HEADER: &str = "x-phoebis-build";

/// `build` as the header's value. A hand-set `PHOEBIS_BUILD_COMMIT` can hold a byte no header carries, and such a
/// build answers `unknown` rather than fail every answer.
pub(crate) fn build_value(build: &str) -> HeaderValue {
    HeaderValue::from_str(build).unwrap_or_else(|_| HeaderValue::from_static("unknown"))
}

/// The document's answer. The gate's middleware never runs on this route, and the layer outside both sets the headers
/// every admin answer carries. Its `no-store` serves the document too, which changes with every binary and names the
/// version, so a browser holding an old copy across an upgrade would list operations the new binary no longer serves.
pub(crate) fn document(text: Bytes) -> Response {
    (
        StatusCode::OK,
        [(CONTENT_TYPE, HeaderValue::from_static("application/json"))],
        text,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::{ModelTtlView, OverrideView, TypeOverrideView};
    use crate::analytics::BurnGroupBy;
    use indexmap::IndexMap;
    use phoebis_ledger::{Direction, FundingFilter, GroupBy, Override, RequestOrder, TypeOverride};
    use phoebis_relay::{CacheTtl, ModelTtl};
    use utoipa::PartialSchema;

    fn every_cell() -> TypeOverride {
        TypeOverride {
            cache_read: Some(0.1),
            cache_write_1h: Some(2.25),
            cache_write_5m: Some(1.25),
            input: Some(1.5),
            output: Some(5.5),
        }
    }

    /// The members a fully set source writes. No captured answer holds a per-model TTL or an override, so these cases
    /// alone hold each mirror's schema to the members of its source.
    fn members(source: &impl serde::Serialize) -> BTreeSet<String> {
        serde_json::to_value(source)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    /// The members a mirror's schema lists.
    fn properties<T: PartialSchema>() -> BTreeSet<String> {
        let schema = serde_json::to_value(T::schema()).unwrap();
        schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    /// Fails unless `source`, as serde writes it, is valid under the served document's schema at the reference `field`,
    /// the schema of the field that serves the mirror, so a field retyped away from its mirror fails as a retyped
    /// mirror does.
    fn assert_fits_mirror(field: &str, source: &impl serde::Serialize) {
        let document = serde_json::to_value(crate::routes::parts().1).unwrap();
        let root = serde_json::json!({
            "components": document["components"],
            "$ref": field,
        });
        let validator = jsonschema::validator_for(&root).expect("the field's schema compiles");
        let value = serde_json::to_value(source).unwrap();
        let errors: Vec<String> = validator
            .iter_errors(&value)
            .map(|e| format!("at {:?}: {e}", e.instance_path().as_str()))
            .collect();
        assert!(
            errors.is_empty(),
            "{value} does not fit its mirror: {errors:?}"
        );
    }

    #[test]
    fn a_model_ttl_with_every_field_set_names_and_types_its_members_as_its_mirror_does() {
        let source = ModelTtl {
            main: CacheTtl::OneHour,
            model: "claude-opus-4-6".to_string(),
            subagent: CacheTtl::FiveMinutes,
        };
        assert_eq!(members(&source), properties::<ModelTtlView>());
        assert_fits_mirror(
            "#/components/schemas/TtlRulesView/properties/models/items",
            &source,
        );
    }

    /// The ledger leaves each unset member of an override out of its answer, so the override with no member and the one
    /// whose type multiplier holds no cell fail where the mirror requires a member.
    #[test]
    fn an_override_with_both_members_set_or_left_out_names_and_types_its_members_as_its_mirror_does(
    ) {
        const OVERRIDES: &str =
            "#/components/schemas/SubscriptionCostsView/properties/overrides/additionalProperties";
        let source = Override {
            type_multiplier: Some(every_cell()),
            weight_by_window: Some(IndexMap::from([
                ("five_hour".to_string(), 1.5),
                ("seven_day".to_string(), 0.75),
            ])),
        };
        assert_eq!(members(&source), properties::<OverrideView>());
        assert_fits_mirror(OVERRIDES, &source);
        assert_fits_mirror(
            OVERRIDES,
            &Override {
                type_multiplier: None,
                weight_by_window: None,
            },
        );
        assert_fits_mirror(
            OVERRIDES,
            &Override {
                type_multiplier: Some(TypeOverride {
                    cache_read: None,
                    cache_write_1h: None,
                    cache_write_5m: None,
                    input: None,
                    output: None,
                }),
                weight_by_window: None,
            },
        );
    }

    #[test]
    fn a_type_override_with_every_cell_set_names_its_members_as_its_mirror_does() {
        assert_eq!(members(&every_cell()), properties::<TypeOverrideView>());
    }

    #[test]
    fn a_build_holding_a_byte_no_header_carries_answers_unknown_in_the_build_header() {
        assert_eq!(super::build_value("0123abc\n4567def"), "unknown");
        assert_eq!(
            super::build_value("0123abc4567def"),
            "0123abc4567def",
            "a build every header carries is its own value"
        );
    }

    /// The words of each parameter of the served document whose schema lists words, under its operation and its name.
    fn served_word_parameters() -> BTreeMap<(String, String), Vec<String>> {
        let document = serde_json::to_value(crate::routes::parts().1).unwrap();
        let mut served = BTreeMap::new();
        for (path, item) in document["paths"].as_object().unwrap() {
            for (method, operation) in item.as_object().unwrap() {
                for parameter in operation["parameters"].as_array().into_iter().flatten() {
                    if let Some(words) = parameter["schema"]["enum"].as_array() {
                        served.insert(
                            (
                                format!("{} {path}", method.to_uppercase()),
                                parameter["name"].as_str().unwrap().to_string(),
                            ),
                            words
                                .iter()
                                .map(|word| word.as_str().unwrap().to_string())
                                .collect(),
                        );
                    }
                }
            }
        }
        served
    }

    // The types come from each route's query struct, the types its extractor parses, while the document lists the
    // words of the marker that the field's attribute names. A copied attribute line parts the two.
    #[test]
    fn each_word_parameter_lists_the_words_of_its_declared_type() {
        let declared = |operation: &str, name: &str, words: &[&str]| {
            (
                (operation.to_string(), name.to_string()),
                words
                    .iter()
                    .map(|word| word.to_string())
                    .collect::<Vec<_>>(),
            )
        };
        let expected = BTreeMap::from([
            declared(
                "GET /admin/analytics/breakdown",
                "funding",
                FundingFilter::WORDS,
            ),
            declared("GET /admin/analytics/breakdown", "group_by", GroupBy::WORDS),
            declared("GET /admin/analytics/burn", "group_by", BurnGroupBy::WORDS),
            declared(
                "GET /admin/analytics/series",
                "funding",
                FundingFilter::WORDS,
            ),
            declared("GET /admin/analytics/series", "group_by", GroupBy::WORDS),
            declared("GET /admin/requests", "dir", Direction::WORDS),
            declared("GET /admin/requests", "order", RequestOrder::WORDS),
            declared("GET /admin/routing-log", "dir", Direction::WORDS),
        ]);
        // A word parameter that the document adds is no mistake, so it passes until its row joins the table. The served
        // map is narrowed to the table's names rather than looked up name by name, so a declared parameter that the
        // document drops still fails.
        let mut served = served_word_parameters();
        served.retain(|parameter, _| expected.contains_key(parameter));
        assert_eq!(served, expected);
    }
}
