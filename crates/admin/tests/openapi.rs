//! The admin listener's OpenAPI document: served without the gate, complete over the route table, one tag per
//! operation, the bearer scheme on every operation but the login and the logout, every refusal an `ErrorBody`, and
//! the capture's answers as the examples.
mod common;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use common::{admin_app_reloading, admin_parts_full, get, json, login, post};
use http_body_util::BodyExt;
use phoebis_admin::{Reloaded, TlsReload};
use phoebis_ledger::{BodyRecord, RequestRecord};
use serde_json::Value;
use tower::ServiceExt;

const DOCUMENT_PATH: &str = "/api-reference/openapi.json";

/// The route table's source, read as text so a route added as a plain `.route` cannot escape the document.
const ROUTES_RS: &str = include_str!("../src/routes.rs");

/// The two catch-alls, the paths a plain `.route(` registers, which the introduction describes.
const PLAIN_ROUTES: &[&str] = &["/admin", "/admin/{*rest}"];

/// Every file under `web/test/fixtures/` and its `routing/` directory by stem, with the operation and the status whose
/// answer schema the file's `body` member validates against. A file the table does not name fails the corpus case,
/// so a new fixture adds its row.
const CORPUS: &[(&str, Option<(&str, u16)>)] = &[
    ("account", Some(("account_show", 200))),
    ("account_catalog", Some(("account_catalog", 200))),
    ("account_catalog_failed", Some(("account_catalog", 200))),
    ("account_catalog_limits", Some(("account_catalog", 200))),
    (
        "account_limit_reset_refused",
        Some(("account_limit_reset_use", 200)),
    ),
    (
        "account_limit_reset_use",
        Some(("account_limit_reset_use", 200)),
    ),
    (
        "account_limit_resets",
        Some(("account_limit_resets_read", 200)),
    ),
    (
        "account_limit_resets_held",
        Some(("account_limit_resets_read", 200)),
    ),
    ("account_quota", Some(("account_quota", 200))),
    ("account_usage", Some(("account_usage", 200))),
    ("account_usage_held", Some(("account_usage", 200))),
    ("account_usage_unread", Some(("account_usage", 200))),
    ("accounts", Some(("accounts_list", 200))),
    ("analytics_accounts", Some(("analytics_accounts", 200))),
    ("analytics_breakdown", Some(("analytics_breakdown", 200))),
    (
        "analytics_breakdown_accounts",
        Some(("analytics_breakdown", 200)),
    ),
    (
        "analytics_breakdown_speed",
        Some(("analytics_breakdown", 200)),
    ),
    ("analytics_budgets", Some(("analytics_budgets", 200))),
    ("analytics_burn", Some(("analytics_burn", 200))),
    ("analytics_guardrails", Some(("analytics_guardrails", 200))),
    ("analytics_placements", Some(("analytics_placements", 200))),
    (
        "analytics_reconciliations",
        Some(("analytics_reconciliations", 200)),
    ),
    (
        "analytics_refusal_categories",
        Some(("analytics_refusal_categories", 200)),
    ),
    ("analytics_rewrites", Some(("analytics_rewrites", 200))),
    ("analytics_series", Some(("analytics_series", 200))),
    ("analytics_series_accounts", Some(("analytics_series", 200))),
    (
        "analytics_unused_allowance",
        Some(("analytics_unused_allowance", 200)),
    ),
    ("attention", Some(("attention_show", 200))),
    ("dashboard", Some(("dashboard_show", 200))),
    ("dashboard_priced", Some(("dashboard_show", 200))),
    ("decision", Some(("request_decision", 200))),
    ("decision_pick", Some(("request_decision", 200))),
    ("decision_refused", Some(("request_decision", 200))),
    ("feature_calls", Some(("feature_calls_list", 200))),
    ("feature_calls_page", Some(("feature_calls_list", 200))),
    ("guardrail_created", Some(("guardrails_create", 201))),
    ("guardrail_presets", Some(("guardrail_presets", 200))),
    ("guardrail_show", Some(("guardrail_show", 200))),
    ("guardrail_test", Some(("guardrails_test", 200))),
    ("guardrail_test_key", Some(("guardrails_test", 200))),
    ("guardrails", Some(("guardrails_list", 200))),
    ("keepalive_overview", Some(("keepalive_overview", 200))),
    ("keepalive_recipes", Some(("keepalive_recipes", 200))),
    ("key_created", Some(("keys_create", 201))),
    ("key_created_full", Some(("keys_create", 201))),
    ("key_models", Some(("key_models", 200))),
    ("key_rotated", Some(("key_rotate", 200))),
    ("keys", Some(("keys_list", 200))),
    ("oauth_session", Some(("pairing_show", 200))),
    ("pairing_started", Some(("pairing_start", 201))),
    ("pool_pins", Some(("pool_pins", 200))),
    ("pool_traffic", Some(("pool_traffic", 200))),
    ("pools", Some(("pools_list", 200))),
    ("pricing", Some(("pricing_show", 200))),
    ("replay", Some(("ledger_replay_parked", 200))),
    ("replay_held", Some(("ledger_replay_parked", 503))),
    ("request", Some(("request_show", 200))),
    ("request_bodies", Some(("request_bodies", 200))),
    ("requests", Some(("requests_list", 200))),
    ("requests_page", Some(("requests_list", 200))),
    ("routing_log", Some(("routing_log_list", 200))),
    ("routing_log_request", Some(("routing_log_list", 200))),
    ("session", Some(("session_show", 200))),
    ("sessions", Some(("sessions_list", 200))),
    ("sessions_costs", Some(("sessions_costs", 200))),
    ("settings", Some(("settings_show", 200))),
    ("system", Some(("system_show", 200))),
    // No route's answer: the bound probes' inputs and statuses, a test's own tables and the routing walk's steps.
    ("bound_refusals", None),
    ("test_tables", None),
    ("walk_steps", None),
    ("walk_steps_v1", None),
];

/// The fixture stems the document carries as examples, each file's `body` member on its operation's answer.
fn example_files() -> impl Iterator<Item = &'static str> {
    CORPUS
        .iter()
        .filter(|(_, target)| target.is_some())
        .map(|(stem, _)| *stem)
}

fn fixtures_dir() -> std::path::PathBuf {
    std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../web/test/fixtures")
}

/// The app and the parsed document. The fake upstream rides along so the app outlives the test's requests.
async fn document() -> (axum::Router, fake_upstream::FakeUpstream, Value) {
    let (app, up) = common::admin_app().await;
    let response = get(&app, DOCUMENT_PATH, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let document = json(response).await;
    (app, up, document)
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

/// Every operation of the document as (path, method, operation).
fn operations(document: &Value) -> Vec<(String, String, &Value)> {
    let mut out = Vec::new();
    for (path, item) in document["paths"].as_object().expect("paths") {
        for (method, operation) in item.as_object().expect("a path item") {
            if ["get", "post", "put", "patch", "delete"].contains(&method.as_str()) {
                out.push((path.clone(), method.clone(), operation));
            }
        }
    }
    out
}

/// The operation the fixture's `route` member names and the status its body is the example of: the `503` for the
/// replay's held answer, the one `2xx` otherwise.
fn target<'a>(document: &'a Value, stem: &str) -> (&'a Value, String) {
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join(format!("{stem}.json"))).unwrap(),
    )
    .unwrap();
    let route = file["route"]
        .as_str()
        .unwrap_or_else(|| panic!("{stem}.json names no route"));
    let (method, path) = route.split_once(' ').unwrap();
    let path = path.split('?').next().unwrap();
    let (_, _, operation) = operations(document)
        .into_iter()
        .find(|(pattern, m, _)| m.eq_ignore_ascii_case(method) && matches(pattern, path))
        .unwrap_or_else(|| panic!("{stem}.json: no operation at {route}"));
    let responses = operation["responses"].as_object().unwrap();
    let status = if stem == "replay_held" {
        "503".to_string()
    } else {
        responses
            .keys()
            .find(|s| s.starts_with('2'))
            .expect("a success response")
            .clone()
    };
    (operation, status)
}

/// The example the fixture is, whether the response's one `example` or its named one.
fn example_of<'a>(operation: &'a Value, status: &str, stem: &str) -> &'a Value {
    let content = &operation["responses"][status]["content"]["application/json"];
    if content["example"].is_object() {
        &content["example"]
    } else {
        &content["examples"][stem]["value"]
    }
}

/// The answer schema of the operation at `status`.
fn answer_schema<'a>(document: &'a Value, operation_id: &str, status: u16) -> &'a Value {
    let (_, _, operation) = operations(document)
        .into_iter()
        .find(|(_, _, operation)| operation["operationId"] == operation_id)
        .unwrap_or_else(|| panic!("no operation is {operation_id}"));
    let schema =
        &operation["responses"][status.to_string()]["content"]["application/json"]["schema"];
    assert!(
        schema.is_object(),
        "{operation_id} {status} declares no JSON schema"
    );
    schema
}

/// The first error of `body` against the answer schema of the operation at `status`, its instance path first. The
/// schema compiles inside a root that carries the document's `components`, so every `$ref` the document writes
/// resolves in place.
fn schema_error(document: &Value, operation_id: &str, status: u16, body: &Value) -> Option<String> {
    let schema = answer_schema(document, operation_id, status);
    let root = serde_json::json!({
        "components": document["components"],
        "$defs": { "answer": schema },
        "$ref": "#/$defs/answer",
    });
    let validator = jsonschema::validator_for(&root)
        .unwrap_or_else(|e| panic!("{operation_id} {status}: the schema does not compile: {e}"));
    validator
        .validate(body)
        .err()
        .map(|e| format!("at {:?}: {e}", e.instance_path().as_str()))
}

/// Whether `value` fits `schema`, compiled once per schema inside a root that carries the document's `components`.
fn fits(
    document: &Value,
    validators: &mut BTreeMap<String, jsonschema::Validator>,
    schema: &Value,
    value: &Value,
) -> bool {
    validators
        .entry(schema.to_string())
        .or_insert_with(|| {
            let root = serde_json::json!({
                "components": document["components"],
                "$defs": { "branch": schema },
                "$ref": "#/$defs/branch",
            });
            jsonschema::validator_for(&root).expect("a member of the document compiles")
        })
        .is_valid(value)
}

/// The pointer of the first member that `value` leaves out although its schema admits null. A route writes a member
/// of that schema as null, so a capture without it lost a member that the type writes, and the validator passes the
/// capture since the member is optional. The walk follows a `$ref`, each member of an `allOf`, an array's `items` and
/// a map's `additionalProperties`. At a `oneOf` or an `anyOf` it takes the one member that the value fits, since a row
/// of one kind leaves out the members of another.
fn omitted_nullable(
    document: &Value,
    validators: &mut BTreeMap<String, jsonschema::Validator>,
    schema: &Value,
    value: &Value,
    pointer: &str,
) -> Option<String> {
    if value.is_null() {
        return None;
    }
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference.rsplit('/').next().unwrap();
        let target = &document["components"]["schemas"][name];
        return omitted_nullable(document, validators, target, value, pointer);
    }
    for member in schema["allOf"].as_array().into_iter().flatten() {
        if let Some(found) = omitted_nullable(document, validators, member, value, pointer) {
            return Some(found);
        }
    }
    for key in ["anyOf", "oneOf"] {
        let Some(members) = schema[key].as_array() else {
            continue;
        };
        let values: Vec<&Value> = members.iter().filter(|m| m["type"] != "null").collect();
        let member = match values.as_slice() {
            [one] => one,
            _ => values
                .iter()
                .find(|m| fits(document, validators, m, value))
                .unwrap_or_else(|| panic!("{pointer}: the value fits no member of its {key}")),
        };
        if let Some(found) = omitted_nullable(document, validators, member, value, pointer) {
            return Some(found);
        }
    }
    match value {
        Value::Object(members) => {
            let properties = schema["properties"].as_object();
            for (name, property) in properties.into_iter().flatten() {
                let below = format!("{pointer}/{name}");
                let found = match members.get(name) {
                    None if admits_null(property) => Some(below),
                    None => None,
                    Some(member) => {
                        omitted_nullable(document, validators, property, member, &below)
                    }
                };
                if found.is_some() {
                    return found;
                }
            }
            let rest = &schema["additionalProperties"];
            if !rest.is_object() {
                return None;
            }
            members
                .iter()
                .filter(|(name, _)| !properties.is_some_and(|p| p.contains_key(*name)))
                .find_map(|(name, member)| {
                    omitted_nullable(
                        document,
                        validators,
                        rest,
                        member,
                        &format!("{pointer}/{name}"),
                    )
                })
        }
        Value::Array(items) => items.iter().enumerate().find_map(|(i, item)| {
            omitted_nullable(
                document,
                validators,
                &schema["items"],
                item,
                &format!("{pointer}/{i}"),
            )
        }),
        _ => None,
    }
}

/// The paths that each operation reaching them answers as null by construction, so no capture can fill them.
const NULL_BY_CONSTRUCTION: &[&str] = &[
    // `request_events` reads a request's events by its session or its id, and the two writers that set an actor, the
    // `limit_reset_claimed` row and the mirror's `registry_changed` row, leave both columns null. `system_show` reads
    // the `ledger_gap` rows, which both of their writers, the ledger's writer and a request's assembly, leave with no
    // actor.
    "Event/actor",
];

/// The paths that a supported operation fills but no capture of this corpus can hold.
const NOT_CAPTURED: &[&str] = &[
    // `keys_create` writes null. `key_rotate` answers the row that it reads back behind the reload, so only a request
    // under the retired secret between the rotation's write and that read fills the member, and a capture sends one
    // request at a time.
    "KeyCreated/retired_secret_last_used_at",
    // `keys_create` writes null. `key_rotate` refuses a revoked key and reads its row back behind the reload, so only
    // a revoke between the rotation's write and that read fills the member, and a capture sends one request at a time.
    "KeyCreated/revoked_at",
    // Stamped when the ledger's channel drops a record, and a channel that drops would lose the capture's own seed.
    "LedgerStats/last_gap_at",
    // A price file's path on the capture's host, which two captures would not agree on.
    "PricingSource/path",
    // A price file's path on the capture's host, which two captures would not agree on.
    "Storage/api_prices_path",
    // A price file's path on the capture's host, which two captures would not agree on.
    "Storage/subscription_costs_path",
];

/// Each path of the two lists that the record holds a value at, so neither list can hide a member that turned live.
fn listed_yet_filled(record: &BTreeMap<String, bool>) -> Vec<&'static str> {
    NULL_BY_CONSTRUCTION
        .iter()
        .chain(NOT_CAPTURED)
        .filter(|path| record.get(**path) == Some(&true))
        .copied()
        .collect()
}

/// Notes in `record` whether `value` holds a value at each schema path that the walk reaches. A null fits every
/// nullable type, so a member that no capture holds as a value leaves its declared type unread by the corpus case. A
/// path starts at the innermost component that the walk entered through a `$ref`, or at `path` above the first one,
/// since a component declares a member's type once for every operation that answers it. An array's index and a map's
/// key fold to one segment, so the rows of a list share their paths. The walk takes the branches of
/// `omitted_nullable`, and at each object it notes each member that the schema declares, one that the body leaves out
/// among them.
fn note_values(
    document: &Value,
    validators: &mut BTreeMap<String, jsonschema::Validator>,
    schema: &Value,
    value: &Value,
    path: &str,
    record: &mut BTreeMap<String, bool>,
) {
    if value.is_null() {
        return;
    }
    if let Some(reference) = schema["$ref"].as_str() {
        let name = reference.rsplit('/').next().unwrap();
        let target = &document["components"]["schemas"][name];
        return note_values(document, validators, target, value, name, record);
    }
    for member in schema["allOf"].as_array().into_iter().flatten() {
        note_values(document, validators, member, value, path, record);
    }
    for key in ["anyOf", "oneOf"] {
        let Some(members) = schema[key].as_array() else {
            continue;
        };
        let values: Vec<&Value> = members.iter().filter(|m| m["type"] != "null").collect();
        let member = match values.as_slice() {
            [one] => one,
            _ => values
                .iter()
                .find(|m| fits(document, validators, m, value))
                .unwrap_or_else(|| panic!("{path}: the value fits no member of its {key}")),
        };
        note_values(document, validators, member, value, path, record);
    }
    match value {
        Value::Object(members) => {
            let properties = schema["properties"].as_object();
            for (name, property) in properties.into_iter().flatten() {
                let below = format!("{path}/{name}");
                note(record, &below, members.get(name));
                if let Some(member) = members.get(name) {
                    note_values(document, validators, property, member, &below, record);
                }
            }
            let rest = &schema["additionalProperties"];
            if !rest.is_object() {
                return;
            }
            let below = format!("{path}/{{}}");
            for (_, member) in members
                .iter()
                .filter(|(name, _)| !properties.is_some_and(|p| p.contains_key(*name)))
            {
                note(record, &below, Some(member));
                note_values(document, validators, rest, member, &below, record);
            }
        }
        Value::Array(items) => {
            let below = format!("{path}/[]");
            for item in items {
                note(record, &below, Some(item));
                note_values(document, validators, &schema["items"], item, &below, record);
            }
        }
        _ => {}
    }
}

/// Marks the path filled where `member` holds a value, and notes it unfilled where the body holds null or leaves the
/// member out.
fn note(record: &mut BTreeMap<String, bool>, path: &str, member: Option<&Value>) {
    *record.entry(path.to_string()).or_default() |= member.is_some_and(|m| !m.is_null());
}

/// Whether a body of the account rollups holds a window with a sample, read by `sampled_at`, the member that the
/// window's schema requires for the sample's instant. Each hour lists the base windows as null until a sample fills
/// one, so a body with hours and no sample answers false.
fn holds_a_sample(body: &Value) -> bool {
    body["accounts"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|account| account["hours"].as_array().into_iter().flatten())
        .flat_map(|hour| hour["windows"].as_object().into_iter().flatten())
        .any(|(_, window)| !window["sampled_at"].is_null())
}

#[tokio::test]
async fn the_document_is_served_without_the_gate_as_no_store_json() {
    let (app, _up, document) = document().await;
    let response = get(&app, DOCUMENT_PATH, None).await;
    assert_eq!(response.headers()["content-type"], "application/json");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert_eq!(response.headers()["x-content-type-options"], "nosniff");
    assert_eq!(
        response.headers()["x-phoebis-build"],
        common::FIXTURE_BUILD_COMMIT
    );
    assert!(response
        .headers()
        .get("access-control-allow-origin")
        .is_none());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    println!("the document is {} bytes", bytes.len());
    assert_eq!(document["openapi"], "3.1.0");
    assert_eq!(document["info"]["version"], env!("CARGO_PKG_VERSION"));
}

#[tokio::test]
async fn a_wrong_bearer_on_the_document_answers_200_and_never_counts_toward_the_throttle() {
    let (app, _up, _document) = document().await;
    for _ in 0..5 {
        let request = Request::builder()
            .method(Method::GET)
            .uri(DOCUMENT_PATH)
            .header("authorization", "Bearer not-the-secret")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the gate never sees the document's route"
        );
    }
    let login = post(&app, "/admin/session", r#"{"secret":"admin-secret"}"#, None).await;
    assert_eq!(
        login.status(),
        StatusCode::NO_CONTENT,
        "five wrong bearers on the document throttled nothing"
    );
}

#[tokio::test]
async fn every_route_of_the_table_is_an_operation_and_the_plain_routes_are_the_listed_ones() {
    let (_app, _up, document) = document().await;
    let mut plain = BTreeSet::new();
    let mut rest = ROUTES_RS;
    while let Some(at) = rest.find(".route(") {
        let after = &rest[at + ".route(".len()..];
        let literal = after.trim_start();
        if let Some(path) = literal.strip_prefix('"') {
            plain.insert(path[..path.find('"').unwrap()].to_string());
        }
        rest = after;
    }
    let listed: BTreeSet<String> = PLAIN_ROUTES.iter().map(|p| p.to_string()).collect();
    assert_eq!(
        plain, listed,
        "a route registered with a plain .route is outside the document"
    );
    let registrations = ROUTES_RS.matches("routes!(").count();
    assert_eq!(
        registrations,
        document["paths"].as_object().unwrap().len(),
        "one routes! call per document path"
    );
    let handlers: usize = ROUTES_RS
        .split("routes!(")
        .skip(1)
        .map(|call| {
            call[..call.find(')').unwrap()]
                .split(',')
                .filter(|h| !h.trim().is_empty())
                .count()
        })
        .sum();
    assert_eq!(
        handlers,
        operations(&document).len(),
        "one handler per operation"
    );
}

#[tokio::test]
async fn every_operation_has_a_unique_id_and_exactly_one_of_the_declared_tags() {
    let (_app, _up, document) = document().await;
    let declared: Vec<&str> = document["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    let mut ids = BTreeSet::new();
    for (path, method, operation) in operations(&document) {
        let id = operation["operationId"]
            .as_str()
            .unwrap_or_else(|| panic!("{method} {path} has no id"));
        assert!(ids.insert(id.to_string()), "{id} is declared twice");
        let tags = operation["tags"]
            .as_array()
            .unwrap_or_else(|| panic!("{id} has no tag"));
        assert_eq!(tags.len(), 1, "{id} carries one tag");
        assert!(
            declared.contains(&tags[0].as_str().unwrap()),
            "{id}: {}",
            tags[0]
        );
    }
}

#[tokio::test]
async fn every_operation_requires_the_bearer_except_the_login_and_the_logout() {
    let (_app, _up, document) = document().await;
    let scheme = &document["components"]["securitySchemes"]["bearer"];
    assert_eq!(scheme["type"], "http");
    assert_eq!(scheme["scheme"], "bearer");
    assert_eq!(document["security"], serde_json::json!([{ "bearer": [] }]));
    for (_, _, operation) in operations(&document) {
        let id = operation["operationId"].as_str().unwrap();
        match id {
            "session_login" | "session_logout" => {
                assert_eq!(
                    operation["security"],
                    serde_json::json!([]),
                    "{id} opts out of the bearer"
                )
            }
            _ => assert!(
                operation["security"].is_null(),
                "{id} inherits the document's bearer requirement"
            ),
        }
    }
}

#[tokio::test]
async fn every_operation_declares_one_success_and_its_refusals_as_error_bodies() {
    let (_app, _up, document) = document().await;
    for (_, _, operation) in operations(&document) {
        let id = operation["operationId"].as_str().unwrap();
        let responses = operation["responses"].as_object().unwrap();
        let successes: Vec<&String> = responses.keys().filter(|s| s.starts_with('2')).collect();
        assert_eq!(
            successes.len(),
            1,
            "{id} declares one success: {successes:?}"
        );
        for (status, response) in responses.iter().filter(|(s, _)| !s.starts_with('2')) {
            let shared = response["$ref"]
                .as_str()
                .map(|r| r.starts_with("#/components/responses/"))
                .unwrap_or(false);
            let inline = response["content"]["application/json"]["schema"]["$ref"]
                == "#/components/schemas/ErrorBody";
            assert!(shared || inline, "{id} {status}: the body is an ErrorBody");
            if status == "409" {
                let coded = [
                    "account_limit_reset_use",
                    "account_limit_resets_read",
                    "account_patch",
                    "guardrail_patch",
                    "key_patch",
                    "pairing_confirm",
                    "pool_patch",
                ]
                .contains(&id);
                assert_eq!(
                    response["headers"]["x-phoebis-error-code"].is_object(),
                    coded,
                    "{id} 409: the code header on the operations whose 409 carries a code, and on no other"
                );
                if id == "pairing_confirm" {
                    let code = response["headers"]["x-phoebis-error-code"]["description"]
                        .as_str()
                        .unwrap();
                    assert!(
                        code.starts_with("`sealed_under_another_key`"),
                        "{id} 409: the header names the code: {code}"
                    );
                    let bullets = response["description"].as_str().unwrap();
                    assert!(
                        bullets.contains(
                            "- `{label} holds a credential sealed under another storage key, so disconnect it before pairing again`, which carries the `sealed_under_another_key` code"
                        ),
                        "{id} 409: the sealed slot's refusal among the bullets: {bullets}"
                    );
                }
            }
        }
    }
    let registry = &document["components"]["responses"]["RegistryUnavailable"];
    assert!(registry["headers"]["x-phoebis-error-code"].is_object());
    for name in [
        "StorageFailure",
        "LedgerFailure",
        "RouterUnavailable",
        "RegistryUnavailable",
    ] {
        let component = &document["components"]["responses"][name];
        assert_eq!(
            component["content"]["application/json"]["schema"]["$ref"],
            "#/components/schemas/ErrorBody",
            "{name}"
        );
    }
}

#[tokio::test]
async fn every_example_is_its_fixtures_body_member_and_the_count_holds() {
    let (_app, _up, document) = document().await;
    let mut on_disk: Vec<String> = std::fs::read_dir(fixtures_dir())
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .map(|e| e.path().file_stem().unwrap().to_string_lossy().into_owned())
        .filter(|stem| stem != "bound_refusals" && stem != "test_tables")
        .collect();
    on_disk.sort();
    let mut listed: Vec<String> = example_files().map(|s| s.to_string()).collect();
    listed.sort();
    assert_eq!(
        listed, on_disk,
        "every route fixture on disk is an example, and no other file is"
    );
    // The places the fixture manifest targets, each with the stems it attaches: a place carries as many examples
    // as stems, so a fixture attached twice or to the wrong place fails here, while a hand-written example (a
    // login refusal, the TLS reload's success) sits at a place no stem targets and is held by the next case.
    let mut places: BTreeMap<(String, String), Vec<&str>> = BTreeMap::new();
    for stem in example_files() {
        let (operation, status) = target(&document, stem);
        places
            .entry((
                operation["operationId"].as_str().unwrap().to_string(),
                status.to_string(),
            ))
            .or_default()
            .push(stem);
    }
    let mut attached = 0;
    for (_, _, operation) in operations(&document) {
        let id = operation["operationId"].as_str().unwrap();
        for (status, response) in operation["responses"].as_object().unwrap() {
            let Some(stems) = places.get(&(id.to_string(), status.clone())) else {
                continue;
            };
            let content = &response["content"]["application/json"];
            let count = content["example"].is_object() as usize
                + content["examples"]
                    .as_object()
                    .map(|m| m.len())
                    .unwrap_or(0);
            assert_eq!(
                count,
                stems.len(),
                "{id} {status}: one example per fixture {stems:?}"
            );
            attached += count;
        }
    }
    assert_eq!(
        attached,
        example_files().count(),
        "every listed fixture is attached once"
    );
    for stem in example_files() {
        let file: Value = serde_json::from_str(
            &std::fs::read_to_string(fixtures_dir().join(format!("{stem}.json"))).unwrap(),
        )
        .unwrap();
        let (operation, status) = target(&document, stem);
        let example = example_of(operation, &status, stem);
        assert_eq!(
            example, &file["body"],
            "{stem}.json is the example as captured"
        );
        assert!(
            example.get("route").is_none(),
            "{stem}.json: the wrapper is not the example"
        );
    }
}

#[tokio::test]
async fn every_hand_written_example_parses_and_fits_its_schema() {
    let (_app, _up, document) = document().await;
    let mut targeted: BTreeSet<(String, String)> = BTreeSet::new();
    for stem in example_files() {
        let (operation, status) = target(&document, stem);
        targeted.insert((
            operation["operationId"].as_str().unwrap().to_string(),
            status.to_string(),
        ));
    }
    let mut seen = 0;
    for (_, _, operation) in operations(&document) {
        let id = operation["operationId"].as_str().unwrap();
        for (status, response) in operation["responses"].as_object().unwrap() {
            if targeted.contains(&(id.to_string(), status.clone())) {
                continue;
            }
            let content = &response["content"]["application/json"];
            let examples: Vec<&Value> = content["example"]
                .as_object()
                .map(|_| &content["example"])
                .into_iter()
                .chain(
                    content["examples"]
                        .as_object()
                        .into_iter()
                        .flat_map(|m| m.values().map(|e| &e["value"])),
                )
                .collect();
            let mut schema = &content["schema"];
            if let Some(reference) = schema["$ref"].as_str() {
                schema = &document["components"]["schemas"][reference.rsplit('/').next().unwrap()];
            }
            for example in examples {
                let object = example
                    .as_object()
                    .unwrap_or_else(|| panic!("{id} {status}: the example is a JSON object"));
                let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
                let properties: BTreeSet<&str> = schema["properties"]
                    .as_object()
                    .unwrap()
                    .keys()
                    .map(String::as_str)
                    .collect();
                assert!(
                    keys.is_subset(&properties),
                    "{id} {status}: every key of the example is a property of its schema"
                );
                for required in schema["required"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
                {
                    assert!(
                        keys.contains(required.as_str().unwrap()),
                        "{id} {status}: the example carries the required {required}"
                    );
                }
                seen += 1;
            }
        }
    }
    assert!(
        seen >= 3,
        "the three login refusals at least carry a hand-written example, {seen} found"
    );
}

#[tokio::test]
async fn every_fixture_validates_against_the_answer_schema_its_table_row_names() {
    let (_app, _up, document) = document().await;
    let table: BTreeMap<&str, Option<(&str, u16)>> = CORPUS.iter().copied().collect();
    let mut files = Vec::new();
    for dir in [fixtures_dir(), fixtures_dir().join("routing")] {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|x| x == "json") {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut seen = BTreeSet::new();
    let mut validators = BTreeMap::new();
    let mut record = BTreeMap::new();
    for path in &files {
        let stem = path.file_stem().unwrap().to_str().unwrap();
        seen.insert(stem);
        let row = table
            .get(stem)
            .unwrap_or_else(|| panic!("add {stem} to the corpus table"));
        let Some((operation_id, status)) = *row else {
            continue;
        };
        let file: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let route = file["route"]
            .as_str()
            .unwrap_or_else(|| panic!("{stem}.json names no route"));
        let (method, at) = route.split_once(' ').unwrap();
        let at = at.split('?').next().unwrap();
        // A literal segment wins over a parameter, as the router matches, so `/guardrails/presets` reads its own
        // operation rather than the one at `/guardrails/{id}`.
        let served = operations(&document)
            .into_iter()
            .filter(|(pattern, m, _)| m.eq_ignore_ascii_case(method) && matches(pattern, at))
            .min_by_key(|(pattern, _, _)| pattern.chars().filter(|c| *c == '{').count())
            .map(|(_, _, operation)| operation["operationId"].clone());
        assert_eq!(
            served,
            Some(Value::from(operation_id)),
            "{stem}.json: its row names the operation that serves its route, {route}"
        );
        if let Some(error) = schema_error(&document, operation_id, status, &file["body"]) {
            panic!("{stem}.json does not fit {operation_id} {status} {error}");
        }
        let schema = answer_schema(&document, operation_id, status);
        if let Some(pointer) =
            omitted_nullable(&document, &mut validators, schema, &file["body"], "")
        {
            panic!(
                "{stem}.json leaves out {pointer}, which {operation_id} {status} admits as null"
            );
        }
        note_values(
            &document,
            &mut validators,
            schema,
            &file["body"],
            &format!("{operation_id} {status}"),
            &mut record,
        );
        if stem == "analytics_accounts" {
            assert!(
                holds_a_sample(&file["body"]),
                "analytics_accounts.json holds no sample in any window"
            );
        }
    }
    let rows: BTreeSet<&str> = table.keys().copied().collect();
    assert_eq!(rows, seen, "every row of the corpus table names a file");
    let unfilled: Vec<String> = record
        .iter()
        .filter(|(path, filled)| {
            !**filled
                && !NULL_BY_CONSTRUCTION.contains(&path.as_str())
                && !NOT_CAPTURED.contains(&path.as_str())
        })
        .map(|(path, _)| {
            format!(
                "no capture holds a value at {path}, so the corpus does not read its declared type"
            )
        })
        .collect();
    assert!(unfilled.is_empty(), "{}", unfilled.join("\n"));
    let stale = listed_yet_filled(&record);
    assert!(
        stale.is_empty(),
        "a capture holds a value at {stale:?}, which a list names as holding none"
    );

    // A captured body with one member renamed must fail, which proves the root reaches the schema it names rather
    // than accepting every body.
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("key_models.json")).unwrap(),
    )
    .unwrap();
    let mut renamed = file["body"].clone();
    let rule = renamed["rules"][1]
        .as_object_mut()
        .expect("key_models.json carries a second rule");
    let pattern = rule.remove("pattern").unwrap();
    rule.insert("glob".to_string(), pattern);
    let error = schema_error(&document, "key_models", 200, &renamed)
        .expect("a body with a renamed member fails its schema");
    assert!(error.starts_with("at \"/rules/1\""), "{error}");
}

/// No capture leaves a nullable member out under an `allOf`, so the corpus case alone passes a walk that skips the
/// members of one.
#[test]
fn the_nullable_walk_names_a_member_left_out_under_an_all_of() {
    let schema = serde_json::json!({"allOf": [
        {"type": "object", "properties": {"a": {"type": ["string", "null"]}}},
    ]});
    let document = serde_json::json!({});
    let walk =
        |value: Value| omitted_nullable(&document, &mut BTreeMap::new(), &schema, &value, "");
    assert_eq!(walk(serde_json::json!({})), Some("/a".to_string()));
    assert_eq!(walk(serde_json::json!({"a": "x"})), None);
}

/// No capture leaves a nullable member out under a `oneOf`, so the corpus case alone passes a walk that reads the
/// members of an `anyOf` alone.
#[test]
fn the_nullable_walk_names_a_member_left_out_under_a_one_of() {
    let schema = serde_json::json!({"oneOf": [
        {"type": "null"},
        {"type": "object", "properties": {"a": {"type": ["string", "null"]}}},
    ]});
    let document = serde_json::json!({});
    let walk =
        |value: Value| omitted_nullable(&document, &mut BTreeMap::new(), &schema, &value, "");
    assert_eq!(walk(serde_json::json!({})), Some("/a".to_string()));
    assert_eq!(walk(serde_json::json!({"a": "x"})), None);
}

/// No capture leaves a nullable member out of a map's value, so the corpus case alone passes a walk that stops at a
/// map's `additionalProperties`.
#[test]
fn the_nullable_walk_names_a_member_left_out_of_a_maps_value() {
    let schema = serde_json::json!({
        "type": "object",
        "additionalProperties": {"type": "object", "properties": {"a": {"type": ["string", "null"]}}},
    });
    let document = serde_json::json!({});
    let walk =
        |value: Value| omitted_nullable(&document, &mut BTreeMap::new(), &schema, &value, "");
    assert_eq!(walk(serde_json::json!({"k": {}})), Some("/k/a".to_string()));
    assert_eq!(walk(serde_json::json!({"k": {"a": "x"}})), None);
}

/// The first guard of the corpus case reads the walk's record, so a walk that took a null for a value, or noted
/// nothing, would let a member that each capture answers as null pass.
#[tokio::test]
async fn the_walk_names_a_nullable_member_unfilled_where_the_body_answers_it_as_null() {
    let (_app, _up, document) = document().await;
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("request.json")).unwrap(),
    )
    .unwrap();
    let mut body = file["body"].clone();
    assert!(
        body["stream_cut"].is_object(),
        "request.json carries a stream cut"
    );
    body["stream_cut"] = Value::Null;
    let mut record = BTreeMap::new();
    note_values(
        &document,
        &mut BTreeMap::new(),
        answer_schema(&document, "request_show", 200),
        &body,
        "request_show 200",
        &mut record,
    );
    assert_eq!(
        record.get("RequestDetail/stream_cut"),
        Some(&false),
        "{record:?}"
    );
}

/// The first guard names a path that the record notes unfilled, so a walk that noted the carried members alone would
/// never name a member that each capture leaves out.
#[tokio::test]
async fn the_walk_names_a_declared_member_unfilled_where_the_body_leaves_it_out() {
    let (_app, _up, document) = document().await;
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("request.json")).unwrap(),
    )
    .unwrap();
    let mut body = file["body"].clone();
    assert!(
        body.as_object_mut()
            .unwrap()
            .remove("stream_cut")
            .is_some_and(|cut| cut.is_object()),
        "request.json carries a stream cut"
    );
    let mut record = BTreeMap::new();
    note_values(
        &document,
        &mut BTreeMap::new(),
        answer_schema(&document, "request_show", 200),
        &body,
        "request_show 200",
        &mut record,
    );
    assert_eq!(
        record.get("RequestDetail/stream_cut"),
        Some(&false),
        "{record:?}"
    );
}

/// The lists excuse their paths from the first guard, so a check that read no list would let a member that a later
/// change fills stay excused while it turned null again.
#[tokio::test]
async fn a_listed_path_that_a_body_fills_fails_the_lists_check() {
    let (_app, _up, document) = document().await;
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("key_created.json")).unwrap(),
    )
    .unwrap();
    let mut body = file["body"].clone();
    body["revoked_at"] = Value::from(1_791_721_000_000_i64);
    let mut record = BTreeMap::new();
    note_values(
        &document,
        &mut BTreeMap::new(),
        answer_schema(&document, "keys_create", 201),
        &body,
        "keys_create 201",
        &mut record,
    );
    assert_eq!(listed_yet_filled(&record), ["KeyCreated/revoked_at"]);
}

/// The second guard of the corpus case reads `holds_a_sample`, so a helper that answered true for windows with no
/// sample would let a capture of the account rollups leave each window's members unread.
#[tokio::test]
async fn an_account_rollup_whose_windows_hold_no_sample_answers_no_sample() {
    let file: Value = serde_json::from_str(
        &std::fs::read_to_string(fixtures_dir().join("analytics_accounts.json")).unwrap(),
    )
    .unwrap();
    let mut body = file["body"].clone();
    for account in body["accounts"].as_array_mut().unwrap() {
        for hour in account["hours"].as_array_mut().unwrap() {
            for (_, window) in hour["windows"].as_object_mut().unwrap() {
                *window = Value::Null;
            }
        }
    }
    assert!(!holds_a_sample(&body));
}

#[tokio::test]
async fn every_examples_key_order_is_its_schemas_property_order() {
    let (_app, _up, document) = document().await;
    for stem in example_files() {
        let (operation, status) = target(&document, stem);
        if !status.starts_with('2') {
            continue;
        }
        let example = example_of(operation, &status, stem);
        let mut schema = &operation["responses"][&status]["content"]["application/json"]["schema"];
        if let Some(reference) = schema["$ref"].as_str() {
            let name = reference.rsplit('/').next().unwrap();
            schema = &document["components"]["schemas"][name];
        }
        let keys: Vec<&String> = example.as_object().unwrap().keys().collect();
        // An optional key the capture left out (`counts` outside a `request` filter) is no order fault, so the
        // schema's properties are read down to the keys the example carries, and the required ones held apart.
        let properties: Vec<&String> = schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .filter(|p| keys.contains(p))
            .collect();
        assert_eq!(
            keys, properties,
            "{stem}.json: the schema lists the example's keys in the wire's order"
        );
        for required in schema["required"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
        {
            assert!(
                keys.iter()
                    .any(|k| k.as_str() == required.as_str().unwrap()),
                "{stem}.json: the required {required} is present"
            );
        }
    }
}

#[tokio::test]
async fn the_request_detail_answers_stream_cut_as_null_or_the_cuts_six_members() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    assert!(
        admits_null(&schemas["RequestDetail"]["properties"]["stream_cut"]),
        "a request without a cut answers null: {}",
        schemas["RequestDetail"]
    );
    let properties: BTreeSet<&str> = schemas["StreamCut"]["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        properties,
        BTreeSet::from([
            "at",
            "attempt",
            "bytes_relayed",
            "code",
            "text",
            "upstream_request_id"
        ])
    );
}

#[tokio::test]
async fn a_session_row_answers_its_effort_and_its_agent_lines() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    let session = &schemas["Session"];
    assert!(
        admits_null(&session["properties"]["effort"]),
        "Session.effort: a row with no pin answers null: {session}"
    );
    let lines = &session["properties"]["agent_contexts"];
    assert!(
        lines["type"] == "array" && !admits_null(lines),
        "Session.agent_contexts: every row answers a list, empty where no line draws: {lines}"
    );
    assert!(
        session["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "agent_contexts")),
        "every row carries its lines: {session}"
    );
    let line = &schemas["AgentContext"];
    let properties: BTreeSet<&str> = line["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        properties,
        BTreeSet::from([
            "account_bound",
            "account_id",
            "agent_id",
            "bind",
            "burn",
            "burn_at",
            "burn_equivalent",
            "burn_unit",
            "burn_usd",
            "burn_window",
            "cache_ttl_ms",
            "effort",
            "ended",
            "fast",
            "last_input_tokens",
            "last_used_at",
            "lifecycle",
            "model",
            "move_cost",
            "move_drop_cost",
            "move_drop_size",
            "move_size",
            "pinned_at",
            "warm",
            "warm_until"
        ])
    );
    assert!(
        admits_null(&line["properties"]["effort"]),
        "AgentContext.effort: a line answers null where the pin holds none: {line}"
    );
    assert_eq!(
        line["properties"]["warm"]["type"], "boolean",
        "AgentContext.warm: {line}"
    );
}

#[tokio::test]
async fn the_login_takes_stay_logged_in_false_by_default_and_the_session_answers_persistent() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    let input = &schemas["LoginInput"];
    assert_eq!(
        input["properties"]["stay_logged_in"]["type"], "boolean",
        "{input}"
    );
    assert_eq!(input["properties"]["stay_logged_in"]["default"], false);
    assert!(
        !input["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "stay_logged_in")),
        "a login may leave the flag out: {input}"
    );
    let view = &schemas["SessionView"];
    assert_eq!(
        view["properties"]["persistent"]["type"], "boolean",
        "{view}"
    );
    assert!(
        view["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "persistent")),
        "every session answer carries the member: {view}"
    );
}

#[tokio::test]
async fn the_system_and_about_answers_declare_the_build_beside_the_version() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    for name in ["About", "System"] {
        let schema = &schemas[name];
        assert_eq!(
            schema["properties"]["build"]["type"], "string",
            "{name}: {schema}"
        );
        assert!(
            schema["properties"]["build"]["description"]
                .as_str()
                .is_some_and(|text| text.contains("x-phoebis-build")),
            "{name}.build names the header it repeats: {schema}"
        );
        assert!(
            schema["required"]
                .as_array()
                .is_some_and(|r| r.iter().any(|m| m == "build")),
            "every {name} answer carries the member: {schema}"
        );
    }
}

#[tokio::test]
async fn the_account_declares_its_usage_based_class() {
    let (_app, _up, document) = document().await;
    let account = &document["components"]["schemas"]["Account"];
    let member = &account["properties"]["usage_based"];
    assert_eq!(member["type"], "boolean", "{account}");
    assert!(
        account["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "usage_based")),
        "every account answer carries the member: {account}"
    );
}

/// A create answers the secret once, and a client generated from the document would take `secret` as optional where
/// the created key's schema left it out of its required members.
#[tokio::test]
async fn the_created_key_requires_its_secret() {
    let (_app, _up, document) = document().await;
    let reference = answer_schema(&document, "keys_create", 201)["$ref"]
        .as_str()
        .expect("the created key's answer names its schema by reference");
    let created = &document["components"]["schemas"][reference.rsplit('/').next().unwrap()];
    assert!(
        created["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "secret")),
        "every created key's answer carries its secret: {created}"
    );
}

#[tokio::test]
async fn an_unused_allowance_reset_declares_the_plan_and_the_tier_its_reading_carried_nullable() {
    let (_app, _up, document) = document().await;
    let reset = &document["components"]["schemas"]["UnusedAllowanceReset"];
    for member in ["plan", "tier"] {
        let property = &reset["properties"][member];
        assert!(
            admits_null(property),
            "UnusedAllowanceReset.{member}: {reset}"
        );
    }
}

#[tokio::test]
async fn the_account_and_its_edit_declare_the_canceled_flag() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    let account = &schemas["Account"];
    assert_eq!(
        account["properties"]["canceled"]["type"], "boolean",
        "{account}"
    );
    assert!(
        account["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "canceled")),
        "every account answer carries the flag: {account}"
    );
    let input = &schemas["PatchAccountInput"]["properties"]["canceled"];
    assert!(
        types_of(input).contains(&"boolean"),
        "the edit takes the flag: {input}"
    );
}

#[tokio::test]
async fn the_account_declares_its_spend_window_with_the_resets_two_sources_and_its_nullable_amounts(
) {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    assert!(
        admits_null(&schemas["Account"]["properties"]["spend"]),
        "an account the class does not hold answers null: {}",
        schemas["Account"]
    );
    let members = |schema: &str| -> BTreeSet<String> {
        schemas[schema]["properties"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    };
    assert_eq!(
        members("Spend"),
        BTreeSet::from(
            [
                "amounts",
                "observed_at",
                "reset_source",
                "resets_at",
                "utilization"
            ]
            .map(String::from)
        )
    );
    assert_eq!(
        members("SpendAmounts"),
        BTreeSet::from(
            [
                "currency",
                "exponent",
                "limit_minor",
                "polled_at",
                "used_minor"
            ]
            .map(String::from)
        )
    );
    let spend = &schemas["Spend"]["properties"];
    assert!(
        admits_null(&spend["amounts"])
            && admits_null(&schemas["SpendAmounts"]["properties"]["limit_minor"]),
        "no polled row answers no amounts, and a body with no limit no limit: {}",
        schemas["Spend"]
    );
    let description = spend["reset_source"]["description"]
        .as_str()
        .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
    assert!(
        description
            .as_deref()
            .is_some_and(|text| text.contains("`head`") && text.contains("`estimated`")),
        "the reset's source names its two words: {}",
        spend["reset_source"]
    );
}

#[tokio::test]
async fn the_attempt_declares_the_serving_accounts_usage_based_class() {
    let (_app, _up, document) = document().await;
    let attempt = &document["components"]["schemas"]["Attempt"];
    let member = &attempt["properties"]["usage_based"];
    assert_eq!(member["type"], "boolean", "{attempt}");
    assert!(
        attempt["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|m| m == "usage_based")),
        "every attempt answer carries the member: {attempt}"
    );
}

#[tokio::test]
async fn the_pool_policy_inputs_are_closed_as_their_parsers_refuse_an_unknown_field() {
    let (_app, _up, document) = document().await;
    for name in [
        "CacheTtlPolicyInput",
        "KeepalivePolicyInput",
        "ModelTtlInput",
        "TtlRulesInput",
    ] {
        assert_eq!(
            document["components"]["schemas"][name]["additionalProperties"], false,
            "{name}: the parser refuses an unknown field"
        );
    }
}

#[tokio::test]
async fn the_key_input_is_closed() {
    let (_app, _up, document) = document().await;
    let input = &document["components"]["schemas"]["KeyInput"];
    assert!(input.is_object(), "KeyInput is a component");
    assert_eq!(
        input["additionalProperties"], false,
        "KeyInput: the parser refuses an unknown field"
    );
}

/// Whether a rendered schema admits null. Under OpenAPI 3.1 a nullable value is a `type` array naming `null`, and a
/// nullable reference is a `oneOf` with a `null` member.
fn admits_null(schema: &Value) -> bool {
    let typed = match &schema["type"] {
        Value::String(t) => t == "null",
        Value::Array(types) => types.iter().any(|t| t == "null"),
        _ => false,
    };
    typed
        || ["anyOf", "oneOf"].iter().any(|k| {
            schema[*k]
                .as_array()
                .is_some_and(|members| members.iter().any(admits_null))
        })
}

#[tokio::test]
async fn a_key_the_route_leaves_out_rather_than_writing_null_does_not_render_nullable() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    let fields: [(&str, &[&str]); 7] = [
        ("ConditionView", &["name", "path", "selector", "value"]),
        ("GuardrailTestSample", &["key_id", "pool_id"]),
        // The route refuses a present null for a key's feature word, so the document must not offer one.
        ("KeyFeatureAccountsInput", &["artifacts", "connectors"]),
        ("ModelRowView", &["fast", "long_context"]),
        ("OverrideView", &["type_multiplier", "weight_by_window"]),
        ("RoutingLog", &["counts"]),
        (
            "TypeOverrideView",
            &[
                "cache_read",
                "cache_write_1h",
                "cache_write_5m",
                "input",
                "output",
            ],
        ),
    ];
    for (name, keys) in fields {
        for key in keys {
            let property = &schemas[name]["properties"][key];
            assert!(property.is_object(), "{name}.{key} is a property");
            assert!(
                !admits_null(property),
                "{name}.{key}: the key is absent or a value, never null: {property}"
            );
        }
    }
}

/// The JSON types a rendered schema names itself, from a `type` string or a `type` array.
fn types_of(schema: &Value) -> Vec<&str> {
    match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(types) => types.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    }
}

/// Every `oneOf` at or below `node`, each with the JSON pointer that reaches it.
fn one_ofs<'a>(node: &'a Value, pointer: &str, found: &mut Vec<(String, &'a [Value])>) {
    match node {
        Value::Object(map) => {
            for (key, value) in map {
                let below = format!("{pointer}/{key}");
                if key == "oneOf" {
                    if let Some(members) = value.as_array() {
                        found.push((below.clone(), members));
                    }
                }
                one_ofs(value, &below, found);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                one_ofs(item, &format!("{pointer}/{index}"), found);
            }
        }
        _ => {}
    }
}

#[tokio::test]
async fn a_facts_value_is_a_boolean_a_number_a_word_or_a_list_of_words_never_an_integer() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    let mut schema = &schemas["SummaryFact"]["properties"]["value"];
    if let Some(reference) = schema["$ref"].as_str() {
        schema = &schemas[reference.rsplit('/').next().unwrap()];
    }
    let members = schema["oneOf"]
        .as_array()
        .unwrap_or_else(|| panic!("the fact's value renders as a oneOf: {schema}"));
    let types: Vec<Vec<&str>> = members.iter().map(types_of).collect();
    assert_eq!(
        types,
        [
            vec!["boolean"],
            vec!["number"],
            vec!["string"],
            vec!["array"]
        ],
        "the fact's value is a boolean, a number, a word or a list of words: {schema}"
    );
    assert_eq!(
        types_of(&members[3]["items"]),
        ["string"],
        "the list holds words: {schema}"
    );
    assert!(
        types.iter().flatten().all(|t| *t != "integer"),
        "a whole value is a number, so no member is an integer: {schema}"
    );
}

#[tokio::test]
async fn no_one_of_in_the_components_holds_two_numeric_members_since_an_integer_matches_both() {
    let (_app, _up, document) = document().await;
    let mut found = Vec::new();
    one_ofs(
        &document["components"]["schemas"],
        "#/components/schemas",
        &mut found,
    );
    assert!(!found.is_empty(), "the components hold a oneOf to check");
    for (pointer, members) in found {
        let numeric = members
            .iter()
            .filter(|member| {
                types_of(member)
                    .iter()
                    .any(|t| *t == "integer" || *t == "number")
            })
            .count();
        assert!(
            numeric < 2,
            "{pointer}: {numeric} members take a number, so an integer matches more than one: {members:?}"
        );
    }
}

#[tokio::test]
async fn a_captured_body_outside_a_json_object_answers_as_captured_and_the_document_allows_it() {
    let parts = admin_parts_full().await;
    let now = common::NOW;
    let capture = |id: &str, request: &[u8], response: Option<&[u8]>, seen: u64| BodyRecord {
        request_id: id.into(),
        request_body: request.to_vec(),
        response_body: response.map(<[u8]>::to_vec),
        request_len_seen: seen,
        response_len_seen: response.map_or(0, |r| r.len() as u64),
        expires_at: now + 3_600_000,
    };
    let sse = br#"{"model":"claude-sonnet-5","messages":[]}"#;
    for (id, body) in [
        (
            "r-sse",
            capture(
                "r-sse",
                sse,
                Some(b"event: message_stop\ndata: {}\n\n".as_slice()),
                sse.len() as u64,
            ),
        ),
        (
            "r-cut",
            capture("r-cut", br#"{"model":"claude-son"#, None, sse.len() as u64),
        ),
        (
            "r-scalar",
            capture("r-scalar", b"42", Some(b"\"ok\"".as_slice()), 2),
        ),
    ] {
        let row = RequestRecord {
            id: id.into(),
            received_at: now,
            bodies_captured: true,
            ..Default::default()
        };
        parts.db.insert_request(&row, &[], Some(&body)).unwrap();
    }
    let cookie = login(&parts.app, "admin-secret").await;
    let read = json(get(&parts.app, "/admin/requests/r-sse/bodies", Some(&cookie)).await).await;
    assert_eq!(
        read["request"]["model"], "claude-sonnet-5",
        "a JSON capture answers as JSON"
    );
    assert!(
        read["response"]
            .as_str()
            .is_some_and(|s| s.starts_with("event: message_stop")),
        "an SSE stream answers as a string"
    );
    let cut = json(get(&parts.app, "/admin/requests/r-cut/bodies", Some(&cookie)).await).await;
    assert_eq!(
        (cut["request"].as_str(), cut["response"].is_null()),
        (Some(r#"{"model":"claude-son"#), true),
        "a capture cut short answers as a string"
    );
    let scalar =
        json(get(&parts.app, "/admin/requests/r-scalar/bodies", Some(&cookie)).await).await;
    assert_eq!(
        (scalar["request"].as_i64(), scalar["response"].as_str()),
        (Some(42), Some("ok")),
        "a scalar JSON body answers as that scalar"
    );
    let (_app, _up, document) = document().await;
    let bodies = &document["components"]["schemas"]["Bodies"];
    let properties: BTreeSet<&str> = bodies["properties"]
        .as_object()
        .expect("the Bodies schema's properties")
        .keys()
        .map(String::as_str)
        .collect();
    let required: BTreeSet<&str> = bodies["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r.as_str().unwrap())
        .collect();
    assert!(
        required.is_subset(&properties),
        "every required key is a property"
    );
    for answer in [&read, &cut, &scalar] {
        let keys: BTreeSet<&str> = answer
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys, properties,
            "the answer carries the schema's keys and no other"
        );
    }
    for side in ["request", "response"] {
        let schema = &bodies["properties"][side];
        assert!(
            schema.get("properties").is_none() && schema.get("required").is_none(),
            "{side}: the schema restricts no shape"
        );
        assert_ne!(
            schema["type"], "object",
            "{side}: the schema is not an object alone"
        );
        // An any-value schema carries no `type`, so it admits null along with a string, a number and an object.
        assert!(
            schema.get("type").is_none(),
            "{side}: the schema admits any value: {schema}"
        );
    }
}

struct Outcomes(Vec<(&'static str, Reloaded)>);

impl TlsReload for Outcomes {
    fn reload(&self, _now: i64) -> Vec<(&'static str, Reloaded)> {
        self.0.clone()
    }
}

#[tokio::test]
async fn the_reload_route_answers_each_listener_as_exactly_one_of_the_three_closed_shapes() {
    let (_app, _up, document) = document().await;
    let schemas = &document["components"]["schemas"];
    let shapes: Vec<BTreeSet<&str>> = schemas["ListenerOutcome"]["oneOf"]
        .as_array()
        .unwrap()
        .iter()
        .map(|member| {
            let name = member["$ref"].as_str().unwrap().rsplit('/').next().unwrap();
            assert_eq!(
                schemas[name]["additionalProperties"], false,
                "{name}: a closed shape, so no payload fits two members"
            );
            schemas[name]["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect()
        })
        .collect();
    assert_eq!(shapes.len(), 3, "the oneOf names the three shapes");
    let error = "proxy.tls.key_file /etc/phoebis/proxy.key: does not match the certificate in /etc/phoebis/proxy.pem";
    let pair = Reloaded::Pair {
        cert_file: "/etc/phoebis/proxy.pem".into(),
        expires_ms: 1_822_478_400_000,
        days_left: 364,
    };
    let refused = Reloaded::Refused {
        error: error.into(),
    };
    for (outcomes, expected) in [
        (
            vec![("proxy", pair), ("admin", Reloaded::Plain)],
            [("tls", Some(true)), ("plain", None)],
        ),
        (
            vec![("proxy", refused), ("admin", Reloaded::Plain)],
            [("tls", Some(false)), ("plain", None)],
        ),
    ] {
        let (app, _up) = admin_app_reloading(Arc::new(Outcomes(outcomes))).await;
        let cookie = login(&app, "admin-secret").await;
        let answer = json(post(&app, "/admin/tls/reload", "", Some(&cookie)).await).await;
        let listeners = answer["listeners"].as_array().unwrap();
        assert_eq!(listeners.len(), 2, "one object per listener");
        assert_eq!(
            listeners
                .iter()
                .map(|listener| listener["listener"].as_str())
                .collect::<Vec<_>>(),
            [Some("proxy"), Some("admin")],
            "proxy then admin"
        );
        for (listener, (serving, reloaded)) in listeners.iter().zip(expected) {
            let keys: BTreeSet<&str> = listener
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            assert_eq!(
                shapes.iter().filter(|shape| **shape == keys).count(),
                1,
                "{keys:?}: one shape has this field set"
            );
            assert_eq!(
                (listener["serving"].as_str(), listener["reloaded"].as_bool()),
                (Some(serving), reloaded)
            );
        }
        assert_eq!(
            listeners[0]["error"].is_string(),
            listeners[0]["reloaded"] == false,
            "a refused pair carries its line"
        );
    }
}

/// The burn operation's query in the document is the six names its handler reads: the range, the grouping, the
/// account, key and pool filters and the agent groups.
#[tokio::test]
async fn the_burn_operation_declares_the_account_filter_and_the_agent_groups_it_reads() {
    let (_app, _up, document) = document().await;
    let names: BTreeSet<&str> = document["paths"]["/admin/analytics/burn"]["get"]["parameters"]
        .as_array()
        .expect("the burn operation's parameters")
        .iter()
        .filter_map(|parameter| parameter["name"].as_str())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "accounts",
            "group_by",
            "keys",
            "pools",
            "range",
            "user_agent_groups"
        ]),
        "the burn operation's query"
    );
}

/// The refusal count operation's query in the document is the ten names its handler reads: the range, the probe flag
/// and the eight filters.
#[tokio::test]
async fn the_refusal_count_operation_declares_the_range_and_the_filters_it_reads() {
    let (_app, _up, document) = document().await;
    let parameters = document["paths"]["/admin/analytics/refusal_categories"]["get"]["parameters"]
        .as_array()
        .expect("the refusal count operation's parameters");
    let names: BTreeSet<&str> = parameters
        .iter()
        .filter_map(|parameter| parameter["name"].as_str())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from([
            "accounts",
            "clients",
            "include_probes",
            "keys",
            "kinds",
            "models",
            "pools",
            "range",
            "user_agent_groups",
            "user_agents"
        ]),
        "the refusal count operation's query"
    );
}

/// Both logs declare `agent_id` in the query, so a query struct left out of `params`, or one that lost
/// `parameter_in = Query`, which utoipa then writes as `in: path`, fails here.
#[tokio::test]
async fn the_request_log_and_the_routing_log_declare_the_agent_id_filter() {
    let (_app, _up, document) = document().await;
    for path in ["/admin/requests", "/admin/routing-log"] {
        let parameters = document["paths"][path]["get"]["parameters"]
            .as_array()
            .unwrap_or_else(|| panic!("{path}'s parameters"));
        let agent_id = parameters
            .iter()
            .find(|parameter| parameter["name"] == "agent_id")
            .unwrap_or_else(|| panic!("{path} declares agent_id: {parameters:?}"));
        assert_eq!(agent_id["in"], "query", "{agent_id}");
    }
}

/// The unused allowance operation's query in the document is the account filter and the range. The range's default
/// differs from the other analytics queries', and the description is where the document says so.
#[tokio::test]
async fn the_unused_allowance_operation_declares_the_account_filter_and_the_range_with_its_thirty_day_default(
) {
    let (_app, _up, document) = document().await;
    let parameters = document["paths"]["/admin/analytics/unused_allowance"]["get"]["parameters"]
        .as_array()
        .expect("the unused allowance operation's parameters");
    let names: BTreeSet<&str> = parameters
        .iter()
        .filter_map(|parameter| parameter["name"].as_str())
        .collect();
    assert_eq!(
        names,
        BTreeSet::from(["accounts", "range"]),
        "the unused allowance operation's query"
    );
    let range = parameters
        .iter()
        .find(|parameter| parameter["name"] == "range")
        .expect("the range parameter");
    assert!(
        range["description"]
            .as_str()
            .is_some_and(|text| text.contains("Default `30d`")),
        "{range}"
    );
}

/// The overview operation's query in the document is `range` alone, and the console reads the two words and the
/// refusal from the document alone.
#[tokio::test]
async fn the_keepalive_overview_declares_its_range_and_the_refusal_of_another_word() {
    let (_app, _up, document) = document().await;
    let operation = &document["paths"]["/admin/keepalive/overview"]["get"];
    let parameters = operation["parameters"]
        .as_array()
        .expect("the overview's parameters");
    let names: BTreeSet<&str> = parameters
        .iter()
        .filter_map(|parameter| parameter["name"].as_str())
        .collect();
    assert_eq!(names, BTreeSet::from(["range"]), "the overview's query");
    let range = &parameters[0];
    assert_eq!(range["in"], "query", "{range}");
    assert!(
        range["description"]
            .as_str()
            .is_some_and(|text| text.contains("`7d`") && text.contains("`30d`")),
        "{range}"
    );
    assert_eq!(
        operation["responses"]["400"]["content"]["application/json"]["example"],
        serde_json::json!({ "error": "range is 7d or 30d" }),
        "{operation}"
    );
}
