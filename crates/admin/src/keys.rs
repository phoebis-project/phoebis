//! Key routes: issue, edit, rotate, revoke, delete. The secret is shown in the create and rotate answers and
//! nowhere else.

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use phoebis_routing::RegistrySnapshot;
use phoebis_store::{
    stamp_token, ApiKeyRow, AttachmentSubject, CompanionPermission, CompanionPermissions, Feature,
    FeatureOverride, KeyFeatureAccounts, StoreError, ROTATION_GRACE_MS,
};
use serde::Deserialize;
use serde_json::{json, Value};
use utoipa::ToSchema;

use crate::accounts::{check_slug, within_text_bound, ACTOR};
use crate::guardrails::{attachment_refusal, distinct_ids, AttachmentIndex, GuardrailRef};
use crate::openapi::{
    ErrorBody, FeatureAccountIdsView, KeyFeatureAccountView, KeyFeatureAccountsView,
    RegistryUnavailable, StorageFailure,
};
use crate::routes::{
    api_key, double_option, failure, feature_account_refusal, fence_token, parse_object, pool,
    present, reload_or_no_content, reload_or_refuse, session_cutoff, stale_edit, store_failure,
    CreatedId,
};
use crate::rules::{parse_mode, parse_rules, RuleInput};
use crate::{on_store, AdminState};

const DUPLICATE_ID: &str = "a key with this id exists";
const STALE_EDIT: &str = "the key changed while it was being edited, so reload and try again";

/// The key's fields. On a create `id`, `label` and `pool_id` are required. On an edit any subset but `id`. An unknown
/// field in the body is refused.
#[derive(serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyInput {
    /// `[a-z0-9][a-z0-9-]{0,63}`.
    #[serde(default)]
    id: Option<String>,
    /// At most 256 bytes.
    #[serde(default)]
    label: Option<String>,
    /// An existing pool.
    #[serde(default)]
    pool_id: Option<String>,
    /// At most 256 bytes, or null to clear.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<String>, nullable)]
    notes: Option<Option<String>>,
    #[serde(default)]
    enabled: Option<bool>,
    /// Unix milliseconds, or null to clear.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<i64>, nullable)]
    expires_at: Option<Option<i64>>,
    /// An ordered list of `{pattern, not}`, at most 256.
    #[serde(default)]
    model_rules: Option<Vec<RuleInput>>,
    /// `extend` or `replace`.
    #[serde(default)]
    #[schema(example = "extend")]
    model_rules_mode: Option<String>,
    /// Default `true`.
    #[serde(default)]
    long_context_twins: Option<bool>,
    /// The companion routes this key may use: allowance and keepalive, both for a new key.
    #[serde(default)]
    companion_permissions: Option<Vec<String>>,
    /// At most `stats.body_capture_max_hours`, or null to inherit.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<u32>, nullable)]
    body_capture_hours: Option<Option<u32>>,
    /// `true`, `false`, or null to inherit the pool's, default null.
    #[serde(default, deserialize_with = "double_option")]
    #[schema(value_type = Option<bool>, nullable)]
    auto_mode_server: Option<Option<Value>>,
    /// The features to change, each the object of the key row: `account` with an OAuth account of the router, whatever
    /// its pool, `inherit` for the pool's, or `none`. A feature left out keeps its stored value, and a new key starts
    /// at `inherit` for both.
    #[serde(default)]
    feature_accounts: Option<KeyFeatureAccountsInput>,
    /// The key's own guardrail ids in the order it runs them after its pool's, replacing the key's list whole, on an
    /// edit alone: a new key starts with none of its own, so a create refuses the field.
    #[serde(default)]
    guardrails: Option<Vec<String>>,
    /// Optional, the `revision` the row was read at. The write lands only while the key still carries it, and a body
    /// without it fences on the route's own read. A malformed value answers `400`, a stale one `409` under
    /// `stale_edit`. A create accepts it and ignores it, since a create has no row to fence on. `revision` names one
    /// state of one key: an edit, a rotation or a revocation moves it, and a key deleted and created again under the
    /// same id never answers a token its predecessor did, so an edit read before the deletion answers `409` and
    /// writes nothing. A pool the edit names is read first, so an edit onto a pool that does not exist answers `404`
    /// ahead of the token's `400` and `409`.
    // The raw value, kept apart from an absent field, so a present null, a string or a fraction is refused with
    // its own sentence rather than read as "not sent" or refused with the body's.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = u64)]
    expected_revision: Option<Value>,
}

/// A key's claude.ai feature accounts, each optional.
#[derive(serde::Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyFeatureAccountsInput {
    // The raw value, kept apart from an absent word, so a present null is refused rather than read as "not sent":
    // a bare null could mean either `inherit` or `none`.
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = KeyFeatureAccountView)]
    artifacts: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = KeyFeatureAccountView)]
    connectors: Option<Value>,
}

/// The keys, one row each.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyList {
    pub keys: Vec<Key>,
}

/// A key as the registry and the ledger see it.
#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Key {
    pub id: String,
    pub label: String,
    pub notes: Option<String>,
    pub pool_id: String,
    pub enabled: bool,
    pub revoked_at: Option<i64>,
    pub expires_at: Option<i64>,
    #[schema(value_type = Vec<crate::openapi::ModelRuleView>)]
    pub model_rules: Vec<phoebis_store::ModelRule>,
    /// `extend` or `replace`.
    #[schema(example = "extend")]
    pub model_rules_mode: String,
    /// Default `true`.
    pub long_context_twins: bool,
    /// The companion routes this key may use: allowance and keepalive, both for a new key.
    pub companion_permissions: Vec<String>,
    pub body_capture_hours: Option<u32>,
    /// Falls back to the pool's value when the key's own is unset.
    pub effective_body_capture_hours: u32,
    /// `true`, `false`, or null.
    pub auto_mode_server: Option<bool>,
    /// The key's own where set, else the pool's.
    pub effective_auto_mode_server: bool,
    /// The key's own value for each claude.ai feature.
    pub feature_accounts: KeyFeatureAccountsView,
    /// The account each claude.ai feature of the key acts under, null for none: the key's own where it names an
    /// account or none, else the pool's.
    pub effective_feature_accounts: FeatureAccountIdsView,
    pub prefix: String,
    pub created_at: i64,
    /// The key's last create, edit, rotation or revocation. A use never moves it.
    pub updated_at: i64,
    /// The row's edit token, which `PATCH /admin/keys/{id}` takes back as `expected_revision`.
    pub revision: u64,
    pub rotated_at: Option<i64>,
    /// A client request presenting the key. A keepalive probe never moves it.
    pub last_used_at: Option<i64>,
    pub retired_secret_last_used_at: Option<i64>,
    /// Live sessions whose newest request presented the secret the last rotation retired, 0 once the 15-minute
    /// grace ends, and a session the companion mod registered that sent no request since counts as switched.
    pub sessions_on_retired_secret: usize,
    /// The key's own guardrails in position order, which it runs after its pool's. One its pool holds too runs once,
    /// at the pool's position.
    pub guardrails: Vec<GuardrailRef>,
    /// The pool's guardrails in the pool's order, which the key runs first and cannot drop.
    pub pool_guardrails: Vec<GuardrailRef>,
    pub usage_7d: KeyUsage,
    pub lifetime: KeyLifetime,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyUsage {
    /// The dollars of the billed rows alone (fast mode, overage, API key accounts and usage-based seats), a part of
    /// `cost_usd`, a billed probe's among them.
    pub billed_usd: f64,
    /// The estimated cost in dollars, a billed probe's among them, though `requests` and `tokens` leave the probes out.
    pub cost_usd: f64,
    /// The plan-funded rows as the Pro-week figure, whatever tier served them, null where a row priced nothing and 0
    /// with no plan-funded row.
    pub equivalent: Option<f64>,
    pub requests: u64,
    pub tokens: u64,
}

#[derive(serde::Serialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyLifetime {
    /// The dollars of the billed rows alone (fast mode, overage, API key accounts and usage-based seats), a part of
    /// `cost_usd`, a billed probe's among them.
    pub billed_usd: f64,
    /// The estimated cost in dollars, a billed probe's among them, though `requests` leaves the probes out.
    pub cost_usd: f64,
    /// The plan-funded rows as the Pro-week figure, whatever tier served them, null where a row priced nothing and 0
    /// with no plan-funded row.
    pub equivalent: Option<f64>,
    pub requests: u64,
}

/// The key's fields and `secret`, the one answer that carries the secret.
// Declared for the document alone, since `with_secret` answers a `Key` with the secret appended.
#[expect(dead_code)]
#[derive(ToSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct KeyCreated {
    pub id: String,
    pub label: String,
    pub notes: Option<String>,
    pub pool_id: String,
    pub enabled: bool,
    pub revoked_at: Option<i64>,
    pub expires_at: Option<i64>,
    #[schema(value_type = Vec<crate::openapi::ModelRuleView>)]
    pub model_rules: Vec<phoebis_store::ModelRule>,
    #[schema(example = "extend")]
    pub model_rules_mode: String,
    pub long_context_twins: bool,
    pub companion_permissions: Vec<String>,
    pub body_capture_hours: Option<u32>,
    pub effective_body_capture_hours: u32,
    pub auto_mode_server: Option<bool>,
    pub effective_auto_mode_server: bool,
    pub feature_accounts: KeyFeatureAccountsView,
    pub effective_feature_accounts: FeatureAccountIdsView,
    pub prefix: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub revision: u64,
    pub rotated_at: Option<i64>,
    pub last_used_at: Option<i64>,
    pub retired_secret_last_used_at: Option<i64>,
    pub sessions_on_retired_secret: usize,
    pub guardrails: Vec<GuardrailRef>,
    pub pool_guardrails: Vec<GuardrailRef>,
    pub usage_7d: KeyUsage,
    pub lifetime: KeyLifetime,
    /// The secret, issued once.
    pub secret: String,
}

fn new_secret() -> String {
    format!(
        "{}{}",
        phoebis_store::KEY_SECRET_PREFIX,
        phoebis_oauth::generate_state()
    )
}

// The error is a rendered HTTP response, returned once per request and dropped. Boxing it would buy a
// pointer chase and nothing else.
#[allow(clippy::result_large_err)]
fn apply(state: &AdminState, row: &mut ApiKeyRow, input: &KeyInput) -> Result<(), Response> {
    within_text_bound("label", input.label.as_deref())?;
    within_text_bound("notes", input.notes.as_ref().and_then(Option::as_deref))?;
    if let Some(label) = &input.label {
        row.label = label.clone();
    }
    if let Some(notes) = &input.notes {
        row.notes = notes.clone();
    }
    if let Some(enabled) = input.enabled {
        if enabled && row.revoked_at.is_some() {
            return Err(failure(
                StatusCode::CONFLICT,
                "a revoked key cannot be re-enabled",
            ));
        }
        row.enabled = enabled;
    }
    if let Some(expires_at) = input.expires_at {
        row.expires_at = expires_at;
    }
    if let Some(list) = &input.model_rules {
        row.model_rules = parse_rules(list)?;
    }
    if let Some(mode) = &input.model_rules_mode {
        row.model_rules_mode = parse_mode(mode)?;
    }
    if let Some(twins) = input.long_context_twins {
        row.long_context_twins = twins;
    }
    if let Some(words) = &input.companion_permissions {
        row.companion_permissions = CompanionPermissions::from_words(words).map_err(|word| {
            failure(
                StatusCode::BAD_REQUEST,
                &format!(
                    "companion_permissions holds {}, not {word}",
                    CompanionPermission::WORDS.join(" and ")
                ),
            )
        })?;
    }
    if let Some(hours) = input.body_capture_hours {
        if hours.is_some_and(|h| h > state.body_capture_max_hours) {
            return Err(failure(
                StatusCode::BAD_REQUEST,
                "body_capture_hours exceeds stats.body_capture_max_hours",
            ));
        }
        row.body_capture_hours = hours;
    }
    if let Some(value) = &input.auto_mode_server {
        row.auto_mode_server = value
            .as_ref()
            .map(|v| {
                v.as_bool().ok_or_else(|| {
                    failure(
                        StatusCode::BAD_REQUEST,
                        "auto_mode_server must be true, false, or null",
                    )
                })
            })
            .transpose()?;
    }
    if let Some(words) = &input.feature_accounts {
        for (feature, value) in [
            (Feature::Artifacts, &words.artifacts),
            (Feature::Connectors, &words.connectors),
        ] {
            if let Some(value) = value {
                row.feature_accounts
                    .set(feature, feature_override(feature, value)?);
            }
        }
    }
    Ok(())
}

/// A key's value for one feature as the row's object spells it: an account id under `account` and under no other
/// mode, since an id beside `inherit` or `none` would name an account the key does not act under.
#[allow(clippy::result_large_err)]
fn feature_override(feature: Feature, value: &Value) -> Result<FeatureOverride, Response> {
    let word = feature.as_str();
    let value = KeyFeatureAccountView::deserialize(value).map_err(|_| {
        failure(
            StatusCode::BAD_REQUEST,
            &format!("feature_accounts.{word} must be an object with mode and account_id"),
        )
    })?;
    match (value.mode.as_str(), value.account_id) {
        ("account", Some(id)) => Ok(FeatureOverride::Account(id)),
        ("inherit", None) => Ok(FeatureOverride::Inherit),
        ("none", None) => Ok(FeatureOverride::NoAccount),
        ("account" | "inherit" | "none", _) => Err(failure(
            StatusCode::BAD_REQUEST,
            &format!(
                "feature_accounts.{word}.account_id is an account id under the mode account and null under each other"
            ),
        )),
        _ => Err(failure(
            StatusCode::BAD_REQUEST,
            &format!("feature_accounts.{word}.mode must be account, inherit, or none"),
        )),
    }
}

/// The two ledger totals every key row shares, read once per call rather than once per key.
async fn totals(
    state: &AdminState,
) -> (
    BTreeMap<String, phoebis_ledger::Totals>,
    BTreeMap<String, phoebis_ledger::Totals>,
) {
    let now = (state.clock)();
    let hour = phoebis_ledger::hour_of(now);
    let to = phoebis_ledger::hour_end(hour);
    let week_start = crate::lifetime::week_start(hour);
    let live = phoebis_ledger::LiveKeys::from_snapshot(&state.router.snapshot());
    let prices = state.pricing.revisions();
    let tables = state.tables.clone();
    let read = async {
        let by_generation = state
            .old_totals
            .keys
            .get(week_start, || {
                let (prices, tables) = (prices.clone(), tables.clone());
                state.ledger.db().read(move |c| {
                    phoebis_ledger::key_request_totals_by_generation(
                        c,
                        i64::MIN,
                        week_start,
                        &prices,
                        &tables,
                        now,
                    )
                })
            })
            .await?;
        let old = live.live_totals(by_generation);
        let week = state
            .ledger
            .db()
            .read(move |c| {
                phoebis_ledger::key_request_totals(c, week_start, to, &live, &prices, &tables, now)
            })
            .await?;
        Ok::<_, phoebis_ledger::LedgerError>((old, week))
    }
    .await;
    let (old, week) = match read {
        Ok(totals) => totals,
        Err(error) => {
            tracing::warn!(%error, "the key view could not read the ledger, so usage and lifetime totals are empty");
            Default::default()
        }
    };
    let lifetime = crate::lifetime::lifetime_of(old, &week);
    (week, lifetime)
}

/// The (key, generation) sessions the ledger has seen inside the console's own session window, read once
/// rather than once per key row, and only while one of the rows is inside its rotation's grace.
async fn recent_activity(
    state: &AdminState,
    rows: &[ApiKeyRow],
    now: i64,
) -> Vec<phoebis_ledger::SessionActivity> {
    // Every count is 0 without a key inside its grace, so the grouped read is worth running only then.
    if !rows.iter().any(|row| in_rotation_grace(row, now)) {
        return Vec::new();
    }
    let cutoff = session_cutoff(state, now);
    match state
        .ledger
        .db()
        .read_snapshot(move |c| phoebis_ledger::session_activity(c, cutoff))
        .await
    {
        Ok(activity) => activity,
        Err(error) => {
            tracing::warn!(%error, "the key view could not read session activity, so retired-secret counts are empty");
            Vec::new()
        }
    }
}

/// Whether the row's rotation is still inside the grace the previous secret keeps authenticating for; a row
/// outside it, or never rotated, contributes nothing a session-activity read could answer.
fn in_rotation_grace(row: &ApiKeyRow, now: i64) -> bool {
    row.rotated_at
        .is_some_and(|at| now < at + ROTATION_GRACE_MS)
}

// Live sessions whose newest request presented the retired secret of this rotation, while its grace lasts;
// the console says how many sessions still need to switch before the old secret stops working. A session
// last seen on the secret an earlier rotation retired is not on this one: that secret no longer
// authenticates, so the session has already switched or gone.
fn sessions_on_retired_secret(
    row: &ApiKeyRow,
    activity: &[phoebis_ledger::SessionActivity],
    now: i64,
) -> usize {
    if !in_rotation_grace(row, now) {
        return 0;
    }
    activity
        .iter()
        .filter(|s| {
            s.key_id == row.id
                && s.key_generation == row.created_at
                && s.on_retired_secret
                && s.rotation_at == row.rotated_at
        })
        .count()
}

/// List the keys.
#[utoipa::path(
    get,
    path = "/admin/keys",
    operation_id = "keys_list",
    tag = "Keys",
    responses(
        (status = 200, description = "The keys.", body = KeyList),
        (status = 500, response = StorageFailure),
    ),
)]
pub(crate) async fn list(State(state): State<Arc<AdminState>>) -> Response {
    let read = on_store(&state, |state| {
        Ok(match state.store.api_keys() {
            Ok(rows) => AttachmentIndex::read(&state.store).map(|(_, index)| (rows, index)),
            Err(error) => Err(store_failure(error)),
        })
    })
    .await;
    let (rows, index) = match read {
        Ok(Ok(read)) => read,
        Ok(Err(response)) => return response,
        Err(error) => return store_failure(error),
    };
    let (week, lifetime) = totals(&state).await;
    let now = (state.clock)();
    let activity = recent_activity(&state, &rows, now).await;
    let snapshot = state.router.snapshot();
    let keys = rows
        .iter()
        .map(|row| {
            key_json(
                &snapshot,
                row,
                &week,
                &lifetime,
                sessions_on_retired_secret(row, &activity, now),
                &index,
            )
        })
        .collect();
    Json(KeyList { keys }).into_response()
}

/// Create a key.
#[utoipa::path(
    post,
    path = "/admin/keys",
    operation_id = "keys_create",
    tag = "Keys",
    request_body(content = KeyInput, content_type = "application/json"),
    responses(
        (status = 201, description = "The created key.", body = KeyCreated),
        (status = 400, description = "- `body must be a JSON object`, also the answer to an unknown field in the body, or a value past its field's type\n- `id, label, and pool_id are required`\n- `id must match [a-z0-9][a-z0-9-]{0,63}`\n- `label is at most 256 bytes`\n- `notes is at most 256 bytes`\n- `body_capture_hours exceeds stats.body_capture_max_hours`\n- `auto_mode_server must be true, false, or null`\n- `feature_accounts.{feature} must be an object with mode and account_id`: a `null`, or a value that is no such object\n- `feature_accounts.{feature}.mode must be account, inherit, or none`\n- `feature_accounts.{feature}.account_id is an account id under the mode account and null under each other`\n- `feature_accounts names account {id}, which does not exist`, with nothing written\n- `feature_accounts names account {id}, which is an API-key account`, with nothing written\n- `companion_permissions holds allowance and keepalive, not {word}`: the first unknown word of the list\n- `model_rules holds at most 256 entries`\n- `model_rules[{i}]: {reason}`: the entry's index and the grammar's own text\n- `model_rules_mode is extend or replace`\n- `guardrails applies on edit`: a new key starts with none of its own", body = ErrorBody, example = json!({"error": "body must be a JSON object"})),
        (status = 404, description = "`pool not found`", body = ErrorBody, example = json!({"error": "pool not found"})),
        (status = 409, description = "`a key with this id exists`", body = ErrorBody, example = json!({"error": "a key with this id exists"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
pub(crate) async fn create(State(state): State<Arc<AdminState>>, body: Bytes) -> Response {
    let input: KeyInput = match parse_object(&body) {
        Ok(input) => input,
        Err(response) => return response,
    };
    // A new key starts with none of its own, and its pool's list never passes the bound, so a create counts nothing.
    if input.guardrails.is_some() {
        return failure(StatusCode::BAD_REQUEST, "guardrails applies on edit");
    }
    let (Some(id), Some(_), Some(pool_id)) = (&input.id, &input.label, &input.pool_id) else {
        return failure(
            StatusCode::BAD_REQUEST,
            "id, label, and pool_id are required",
        );
    };
    if let Err(refusal) = check_slug(id) {
        return refusal;
    }
    let (id, pool_id) = (id.clone(), pool_id.clone());
    // The digest reads the secret in memory and no registry, so it is taken ahead of the hop.
    let secret = new_secret();
    let (secret_digest, prefix) = (
        state.store.api_key_digest(&secret).to_vec(),
        phoebis_store::key_prefix(&secret),
    );
    let written = on_store(&state, move |state| {
        if let Ok(Some(_)) = state.store.api_key(&id) {
            return Ok(Err(failure(StatusCode::CONFLICT, DUPLICATE_ID)));
        }
        // Read ahead of `apply`, so a missing pool answers its 404 ahead of a text bound's 400, as on the edit.
        if let Err(refusal) = pool(state, &pool_id) {
            return Ok(Err(refusal));
        }
        let now = (state.clock)();
        let mut row = ApiKeyRow {
            id,
            label: String::new(),
            notes: None,
            pool_id,
            enabled: true,
            revoked_at: None,
            expires_at: None,
            model_rules: Vec::new(),
            model_rules_mode: phoebis_store::RulesMode::Extend,
            long_context_twins: true,
            companion_permissions: CompanionPermissions::default(),
            body_capture_hours: None,
            secret_digest,
            prefix,
            incarnation: 1,
            created_at: now,
            updated_at: now,
            rotated_at: None,
            last_used_at: None,
            retired_secret_last_used_at: None,
            auto_mode_server: None,
            feature_accounts: KeyFeatureAccounts::default(),
        };
        if let Err(refusal) = apply(state, &mut row, &input) {
            return Ok(Err(refusal));
        }
        match state.store.insert_api_key(&row, ACTOR) {
            // The store stamps the generation, moving a create that lands inside the previous holder's millisecond
            // one past it, and takes the incarnation. An `<id>@<generation>` selector or a `revision` built from
            // this answer has to name what the store wrote.
            Ok(written) => Ok(Ok((written, now, state.start_reload()))),
            Err(StoreError::PoolNotFound(_)) => {
                Ok(Err(failure(StatusCode::NOT_FOUND, "pool not found")))
            }
            // The check above reads outside the insert, so a create that lost the race for the id arrives here.
            Err(StoreError::IdTaken(_)) => Ok(Err(failure(StatusCode::CONFLICT, DUPLICATE_ID))),
            Err(error) => Ok(Err(feature_account_refusal(error))),
        }
    })
    .await;
    let (row, now, reload) = match written {
        Ok(Ok(written)) => written,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    // The row exists from here on, so every answer, a refusal included, names it to the mutation log.
    let mut response = match reload_or_refuse(reload).await {
        Err(refusal) => refusal,
        Ok(()) => match key_view(&state, &row, now).await {
            Ok(key) => (StatusCode::CREATED, Json(with_secret(key, &secret))).into_response(),
            Err(response) => response,
        },
    };
    response.extensions_mut().insert(CreatedId(row.id));
    response
}

/// Edit a key.
#[utoipa::path(
    patch,
    path = "/admin/keys/{id}",
    operation_id = "key_patch",
    tag = "Keys",
    params(("id" = String, Path, description = "The key's id")),
    request_body(content = KeyInput, content_type = "application/json"),
    responses(
        (status = 200, description = "The key's fields, the same shape as `POST /admin/keys` without `secret`.", body = Key),
        (status = 400, description = "- `body must be a JSON object`, also the answer to an unknown field in the body, or a value past its field's type\n- `expected_revision is the revision the row was read at`: a `null`, or a value that is not a non-negative integer\n- `label is at most 256 bytes`\n- `notes is at most 256 bytes`\n- `body_capture_hours exceeds stats.body_capture_max_hours`\n- `auto_mode_server must be true, false, or null`\n- `feature_accounts.{feature} must be an object with mode and account_id`: a `null`, or a value that is no such object\n- `feature_accounts.{feature}.mode must be account, inherit, or none`\n- `feature_accounts.{feature}.account_id is an account id under the mode account and null under each other`\n- `feature_accounts names account {id}, which does not exist`, with nothing written\n- `feature_accounts names account {id}, which is an API-key account`, with nothing written\n- `companion_permissions holds allowance and keepalive, not {word}`: the first unknown word of the list\n- `model_rules holds at most 256 entries`\n- `model_rules[{i}]: {reason}`: the entry's index and the grammar's own text\n- `model_rules_mode is extend or replace`\n- `guardrails lists {id} twice`\n- `key {id} would hold more than 64 guardrails`, with nothing written, also where a `pool_id` change alone moves the key under a pool whose guardrails take it over the bound", body = ErrorBody, example = json!({"error": "body must be a JSON object"})),
        (status = 404, description = "- `key not found`\n- `pool not found`\n- `guardrail {id} not found`, with nothing written", body = ErrorBody, example = json!({"error": "key not found"})),
        // The header goes ahead of `example`: utoipa-gen 6 takes the comma after an example as its own, so an
        // attribute after it fails to parse.
        (status = 409, description = "- `a revoked key cannot be re-enabled`\n- `the key changed while it was being edited, so reload and try again`, which carries the `stale_edit` code",
            headers(("x-phoebis-error-code" = String, description = "`stale_edit`: the row changed since it was read")),
            body = ErrorBody, example = json!({"error": "a revoked key cannot be re-enabled"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
pub(crate) async fn patch(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let input: KeyInput = match parse_object(&body) {
        Ok(input) => input,
        Err(response) => return response,
    };
    let written = on_store(&state, move |state| {
        let mut row = match api_key(state, &id) {
            Ok(row) => row,
            Err(refusal) => return Ok(Err(refusal)),
        };
        // A pool the edit names is read first, so an edit onto a missing pool answers that ahead of a stale stamp:
        // the reload a 409 asks for would open the same missing pool.
        if let Some(pool_id) = &input.pool_id {
            if let Err(refusal) = pool(state, pool_id) {
                return Ok(Err(refusal));
            }
            row.pool_id = pool_id.clone();
        }
        let read_at = match fence_token(
            input.expected_revision.as_ref(),
            row.incarnation,
            row.updated_at,
            STALE_EDIT,
        ) {
            Ok(stamp) => stamp,
            Err(refusal) => return Ok(Err(refusal)),
        };
        if let Err(refusal) = apply(state, &mut row, &input) {
            return Ok(Err(refusal));
        }
        if let Some(guardrails) = &input.guardrails {
            if let Err(refusal) = distinct_ids("guardrails", guardrails) {
                return Ok(Err(refusal));
            }
        }
        match state.store.update_api_key_with_guardrails(
            &row,
            read_at,
            input.guardrails.as_deref(),
            ACTOR,
        ) {
            Ok(updated_at) => row.updated_at = updated_at,
            Err(StoreError::Stale) => return Ok(Err(stale_edit(STALE_EDIT))),
            Err(StoreError::KeyNotFound(_)) => {
                return Ok(Err(failure(StatusCode::NOT_FOUND, "key not found")))
            }
            Err(StoreError::PoolNotFound(_)) => {
                return Ok(Err(failure(StatusCode::NOT_FOUND, "pool not found")))
            }
            Err(StoreError::GuardrailNotFound(id)) => {
                return Ok(Err(failure(
                    StatusCode::NOT_FOUND,
                    &format!("guardrail {id} not found"),
                )))
            }
            // The store counts the pool the row names, so a `pool_id` change alone is refused here too.
            Err(error @ StoreError::KeyGuardrailBound(_)) => {
                return Ok(Err(attachment_refusal(error)))
            }
            Err(error) => return Ok(Err(feature_account_refusal(error))),
        }
        Ok(Ok((row, state.start_reload())))
    })
    .await;
    let (row, reload) = match written {
        Ok(Ok(written)) => written,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    if let Err(refusal) = reload_or_refuse(reload).await {
        return refusal;
    }
    match key_view(&state, &row, (state.clock)()).await {
        Ok(key) => Json(key).into_response(),
        Err(refusal) => refusal,
    }
}

/// Rotate a key's secret.
#[utoipa::path(
    post,
    path = "/admin/keys/{id}/rotate",
    operation_id = "key_rotate",
    tag = "Keys",
    params(("id" = String, Path, description = "The key's id")),
    responses(
        (status = 200, description = "The key's fields and a new `secret`, issued the same way as `POST /admin/keys`. The previous secret keeps authenticating for 15 minutes after the rotation, so a running session can switch on its own time. A second rotation inside that window ends it at once, and a revocation ends it too. The key list counts the sessions still presenting the previous secret until the grace ends.", body = KeyCreated),
        (status = 404, description = "`key not found`", body = ErrorBody, example = json!({"error": "key not found"})),
        (status = 409, description = "`a revoked key cannot be rotated`", body = ErrorBody, example = json!({"error": "a revoked key cannot be rotated"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
pub(crate) async fn rotate(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    // The digest reads the secret in memory and no registry, so it is taken ahead of the hop.
    let secret = new_secret();
    let (digest, prefix) = (
        state.store.api_key_digest(&secret),
        phoebis_store::key_prefix(&secret),
    );
    let written = {
        let id = id.clone();
        on_store(&state, move |state| {
            let row = match api_key(state, &id) {
                Ok(row) => row,
                Err(refusal) => return Ok(Err(refusal)),
            };
            if row.revoked_at.is_some() {
                return Ok(Err(failure(
                    StatusCode::CONFLICT,
                    "a revoked key cannot be rotated",
                )));
            }
            let now = (state.clock)();
            if let Err(error) = state
                .store
                .rotate_api_key(&id, &digest, &prefix, now, ACTOR)
            {
                return Ok(Err(store_failure(error)));
            }
            Ok(Ok((now, state.start_reload())))
        })
        .await
    };
    let (now, reload) = match written {
        Ok(Ok(written)) => written,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    if let Err(refusal) = reload_or_refuse(reload).await {
        return refusal;
    }
    let row = match on_store(&state, move |state| Ok(api_key(state, &id))).await {
        Ok(Ok(row)) => row,
        Ok(Err(refusal)) => return refusal,
        Err(error) => return store_failure(error),
    };
    match key_view(&state, &row, now).await {
        Ok(key) => Json(with_secret(key, &secret)).into_response(),
        Err(refusal) => refusal,
    }
}

/// Revoke a key.
#[utoipa::path(
    post,
    path = "/admin/keys/{id}/revoke",
    operation_id = "key_revoke",
    tag = "Keys",
    params(("id" = String, Path, description = "The key's id")),
    responses(
        (status = 204, description = "The key is revoked."),
        (status = 404, description = "`key not found`", body = ErrorBody, example = json!({"error": "key not found"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
pub(crate) async fn revoke(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    let written = on_store(&state, move |state| {
        state.store.revoke_api_key(&id, (state.clock)(), ACTOR)?;
        Ok(state.start_reload())
    })
    .await;
    answer_key_write(written).await
}

/// Delete a key.
#[utoipa::path(
    delete,
    path = "/admin/keys/{id}",
    operation_id = "key_delete",
    tag = "Keys",
    params(("id" = String, Path, description = "The key's id")),
    responses(
        (status = 204, description = "The id is free to use again at once. The deleted key's usage stays under the key that spent it, filed by the key's creation time, so a later key under the same id never reads it, and the hourly rollups keep it for `stats.rollup_retention_days` as they keep everything."),
        (status = 404, description = "`key not found`", body = ErrorBody, example = json!({"error": "key not found"})),
        (status = 500, response = StorageFailure),
        (status = 503, response = RegistryUnavailable),
    ),
)]
pub(crate) async fn remove(
    State(state): State<Arc<AdminState>>,
    Path(id): Path<String>,
) -> Response {
    let written = on_store(&state, move |state| {
        state.store.delete_api_key(&id, ACTOR)?;
        Ok(state.start_reload())
    })
    .await;
    answer_key_write(written).await
}

/// The 204 a key's revoke or delete answers once the registry reloads, or the write's refusal.
async fn answer_key_write(
    written: Result<tokio::task::JoinHandle<Result<(), phoebis_routing::ReloadError>>, StoreError>,
) -> Response {
    match written {
        Ok(reload) => reload_or_no_content(reload).await,
        Err(StoreError::KeyNotFound(_)) => failure(StatusCode::NOT_FOUND, "key not found"),
        Err(error) => store_failure(error),
    }
}

/// One key's answer after a write: its guardrails, the shared totals and the sessions on its retired secret. The
/// store read goes first, so a refusal from it answers before any ledger read runs.
#[allow(clippy::result_large_err)]
async fn key_view(state: &Arc<AdminState>, row: &ApiKeyRow, now: i64) -> Result<Key, Response> {
    let (_, index) = on_store(state, |state| Ok(AttachmentIndex::read(&state.store)))
        .await
        .unwrap_or_else(|error| Err(store_failure(error)))?;
    let (week, lifetime) = totals(state).await;
    let activity = recent_activity(state, std::slice::from_ref(row), now).await;
    Ok(key_json(
        &state.router.snapshot(),
        row,
        &week,
        &lifetime,
        sessions_on_retired_secret(row, &activity, now),
        &index,
    ))
}

/// A created or rotated key's answer: the key with its new secret last, the one answer that carries it.
fn with_secret(key: Key, secret: &str) -> Value {
    let mut v = serde_json::to_value(key).expect("a key serializes");
    v["secret"] = json!(secret);
    v
}

/// Never the digest and never the secret.
fn key_json(
    snapshot: &RegistrySnapshot,
    row: &ApiKeyRow,
    week: &BTreeMap<String, phoebis_ledger::Totals>,
    lifetime: &BTreeMap<String, phoebis_ledger::Totals>,
    sessions_on_retired_secret: usize,
    index: &AttachmentIndex,
) -> Key {
    let none = phoebis_ledger::Totals::default();
    let week = week.get(&row.id).unwrap_or(&none);
    let lifetime = lifetime.get(&row.id).unwrap_or(&none);
    Key {
        id: row.id.clone(),
        label: row.label.clone(),
        notes: row.notes.clone(),
        pool_id: row.pool_id.clone(),
        enabled: row.enabled,
        revoked_at: row.revoked_at,
        expires_at: row.expires_at,
        model_rules: row.model_rules.clone(),
        model_rules_mode: row.model_rules_mode.as_str().to_string(),
        long_context_twins: row.long_context_twins,
        companion_permissions: row
            .companion_permissions
            .words()
            .into_iter()
            .map(String::from)
            .collect(),
        body_capture_hours: row.body_capture_hours,
        effective_body_capture_hours: snapshot.body_capture_hours(row),
        auto_mode_server: row.auto_mode_server,
        effective_auto_mode_server: snapshot.auto_mode_server(row),
        feature_accounts: (&row.feature_accounts).into(),
        effective_feature_accounts: FeatureAccountIdsView {
            artifacts: snapshot
                .feature_account(row, Feature::Artifacts)
                .map(String::from),
            connectors: snapshot
                .feature_account(row, Feature::Connectors)
                .map(String::from),
        },
        prefix: row.prefix.clone(),
        created_at: row.created_at,
        updated_at: row.updated_at,
        revision: stamp_token(row.incarnation, row.updated_at),
        rotated_at: row.rotated_at,
        last_used_at: row.last_used_at,
        retired_secret_last_used_at: row.retired_secret_last_used_at,
        sessions_on_retired_secret,
        guardrails: index.refs_for(&AttachmentSubject::Key(row.id.clone())),
        pool_guardrails: index.refs_for(&AttachmentSubject::Pool(row.pool_id.clone())),
        usage_7d: KeyUsage {
            billed_usd: week.billed_usd,
            cost_usd: week.cost_usd,
            equivalent: week.equivalent,
            requests: week.requests,
            tokens: week.tokens,
        },
        lifetime: KeyLifetime {
            billed_usd: lifetime.billed_usd,
            cost_usd: lifetime.cost_usd,
            equivalent: lifetime.equivalent,
            requests: lifetime.requests,
        },
    }
}
