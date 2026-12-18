//! Registry rows: pools, their members, the router's own API keys, the served models of each account, and the
//! change log every write appends to.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use phoebis_guardrails::{Condition, GuardrailAction, GuardrailMode};
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{params, OptionalExtension, Transaction};
use serde::{Deserialize, Serialize};

use crate::accounts::{account_kind_in, delete_and_bury, Tombstones};
use crate::credentials::store_api_key_secret;
use crate::{
    AccountKind, AccountRow, AccountState, NewBundle, Secret, StateCause, Store, StoreError,
    SubscriptionRow, LOCK_POISONED,
};

text_enum! {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum Strategy {
        #[default]
        Pace => "pace",
        Priority => "priority",
        RoundRobin => "round_robin",
    }
}

text_enum! {
    /// Which pins a shedding round may move once the cold ones are moved.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum WarmSessions {
        Always => "always",
        Never => "never",
        #[default]
        WhenNeeded => "when_needed",
    }
}

text_enum! {
    /// When a session on an API-key member returns to a subscription member.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum ReturnToPlan {
        #[default]
        Always => "always",
        Never => "never",
        WhenCold => "when_cold",
    }
}

/// The load-shedding knobs of a pool. `Default` is the balanced preset with the switch on.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shedding {
    /// Off, no shedding round runs. The move off a spent account keeps `migrate_when_spent` as its own toggle.
    pub load_shedding: bool,
    pub shed_cap: f64,
    pub burn_average_seconds: u64,
    pub shed_dwell_seconds: u64,
    pub migrate_when_spent: bool,
    pub warm_sessions: WarmSessions,
}

impl Default for Shedding {
    fn default() -> Self {
        Shedding {
            load_shedding: true,
            shed_cap: 0.5,
            burn_average_seconds: 1800,
            shed_dwell_seconds: 900,
            migrate_when_spent: true,
            warm_sessions: WarmSessions::WhenNeeded,
        }
    }
}

/// The slow-down knobs of a pool. `Default` is the switch off at the shipped figures.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SlowDown {
    pub slow_down: bool,
    pub slow_down_stretch_seconds: u32,
    pub slow_down_hold_seconds: u32,
}

impl Default for SlowDown {
    fn default() -> Self {
        SlowDown {
            slow_down: false,
            slow_down_stretch_seconds: 9000,
            slow_down_hold_seconds: 120,
        }
    }
}

/// The failover, overage-grace, wind-down and return-to-plan knobs of a pool. `Default` is the shipped preset.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Failover {
    pub retry_in_place_seconds: u64,
    pub in_flight_cap: u32,
    pub overage_move_grace_minutes: u32,
    pub wind_down_minutes: u32,
    pub return_to_plan: ReturnToPlan,
    pub return_to_plan_dwell_seconds: u32,
}

impl Default for Failover {
    fn default() -> Self {
        Failover {
            retry_in_place_seconds: 60,
            in_flight_cap: 16,
            overage_move_grace_minutes: 30,
            wind_down_minutes: 30,
            return_to_plan: ReturnToPlan::Always,
            return_to_plan_dwell_seconds: 900,
        }
    }
}

/// One entry of a model rule list: a pattern over the folded canonical id, negated when `not` is set.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModelRule {
    pub pattern: String,
    #[serde(default)]
    pub not: bool,
}

text_enum! {
    /// How a key's own list meets its pool's: `Extend` appends the pool's entries after the key's own, `Replace`
    /// leaves them out. A pool has no mode: it inherits nothing.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum RulesMode {
        #[default]
        Extend => "extend",
        Replace => "replace",
    }
}

text_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum OveragePolicy {
        Allow => "allow",
        Never => "never",
        PreferPlan => "prefer_plan",
    }
}

text_enum! {
    /// Whether a pool holds 7-day room for Fable: `off` holds none, `steer` closes an account to the requests of
    /// the other models while its 7-day room reads under its Fable room, and `refuse` also refuses such a request
    /// where no account is open to it.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum ProtectFableAllowance {
        #[default]
        Off => "off",
        Refuse => "refuse",
        Steer => "steer",
    }
}

text_enum! {
    /// Whether a session or a subagent cohort holds its pin to one account regardless of cache evidence, or only
    /// while the evidence still confirms a warm prefix there.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum AffinityMode {
        #[default]
        Always => "always",
        WhenCached => "when_cached",
    }
}

text_enum! {
    /// Where a subagent of a pinned session lands without a pin of its own: by its cohort's own placement rules, by
    /// the pool's ordinary selection strategy, or beside the session's main agent.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum SubagentPlacement {
        ByCohort => "by_cohort",
        #[default]
        ByStrategy => "by_strategy",
        WithMain => "with_main",
    }
}

text_enum! {
    /// Where a fresh session with no pin of its own lands: by the pool's ordinary selection strategy, or on whichever
    /// account holds the warmest matching prefix.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum SessionPlacement {
        #[default]
        ByStrategy => "by_strategy",
        ByWarmPrefix => "by_warm_prefix",
    }
}

text_enum! {
    /// The period a member's spend budget resets over.
    #[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
    pub enum BudgetPeriod {
        Day => "day",
        #[default]
        Month => "month",
    }
}

/// An account's staged cancellation: off, which carries no end, or on with the end it stages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Cancellation {
    #[default]
    Off,
    On {
        ends_at: Option<i64>,
    },
}

impl Cancellation {
    /// The cancellation a flag and an end name: on with the end for a set flag, off otherwise, which drops the end.
    pub fn from_flag(canceled: bool, ends_at: Option<i64>) -> Cancellation {
        if canceled {
            Cancellation::On { ends_at }
        } else {
            Cancellation::Off
        }
    }

    /// The `canceled` flag and the `subscription_ends_at` value the row stores for it.
    pub fn stored_pair(self) -> (bool, Option<i64>) {
        match self {
            Cancellation::On { ends_at } => (true, ends_at),
            Cancellation::Off => (false, None),
        }
    }
}

/// The pin and placement knobs of a pool beside `affinity_ttl_seconds`; `Default` is the shipped preset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Affinity {
    pub mode: AffinityMode,
    pub subagent_placement: SubagentPlacement,
    pub session_placement: SessionPlacement,
    pub min_shared_prefix_tokens: u64,
}

impl Default for Affinity {
    fn default() -> Self {
        Affinity {
            mode: AffinityMode::Always,
            subagent_placement: SubagentPlacement::ByStrategy,
            session_placement: SessionPlacement::ByStrategy,
            min_shared_prefix_tokens: 20_000,
        }
    }
}

/// The `five_hour_ceiling` a pool is created with: a margin below the 5-hour wall for a stale reading or a large
/// turn, while a session rarely moves off a window it would have finished warm.
pub const DEFAULT_FIVE_HOUR_CEILING: f64 = 0.95;

/// The `weekly_ceiling` a pool is created with: the wall itself, since a share of a week left at its reset is never
/// drawn.
pub const DEFAULT_WEEKLY_CEILING: f64 = 1.0;

text_enum! {
    plain
    /// A claude.ai feature whose calls a key sends under a selected account. The word is the one the registry, the
    /// admin API, the records and the metrics use.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum Feature {
        // Alphabetical by word: `ALL` takes this order, and the admin answer `feature_grants` promises it.
        Artifacts => "artifacts",
        Connectors => "connectors",
    }
}

/// One value for each feature.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PerFeature<T> {
    pub artifacts: T,
    pub connectors: T,
}

impl<T> PerFeature<T> {
    pub fn get(&self, feature: Feature) -> &T {
        match feature {
            Feature::Artifacts => &self.artifacts,
            Feature::Connectors => &self.connectors,
        }
    }

    pub fn set(&mut self, feature: Feature, value: T) {
        match feature {
            Feature::Artifacts => self.artifacts = value,
            Feature::Connectors => self.connectors = value,
        }
    }
}

/// A pool's selection: for each feature the account whose claude.ai the pool's keys act under, `None` for none.
pub type PoolFeatureAccounts = PerFeature<Option<String>>;

impl PoolFeatureAccounts {
    fn accounts(&self) -> impl Iterator<Item = &str> {
        Feature::ALL
            .into_iter()
            .filter_map(|feature| self.get(feature).as_deref())
    }
}

impl FromSql for PoolFeatureAccounts {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let words: BTreeMap<String, String> = json_from_sql(value)?;
        let mut accounts = PoolFeatureAccounts::default();
        for (word, account) in words {
            accounts.set(stored_feature(&word)?, Some(account));
        }
        Ok(accounts)
    }
}

impl ToSql for PoolFeatureAccounts {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let words: BTreeMap<&str, &str> = Feature::ALL
            .into_iter()
            .filter_map(|feature| Some((feature.as_str(), self.get(feature).as_deref()?)))
            .collect();
        json_to_sql(&words)
    }
}

/// A key's value for one feature: the pool's selection, none, or an account of its own.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum FeatureOverride {
    Account(String),
    #[default]
    Inherit,
    NoAccount,
}

impl FeatureOverride {
    /// `account`, `inherit` or `none`, the word the admin API and the change log name the value by.
    pub fn mode(&self) -> &'static str {
        match self {
            FeatureOverride::Account(_) => "account",
            FeatureOverride::Inherit => "inherit",
            FeatureOverride::NoAccount => "none",
        }
    }

    /// The account's id under `Account`, `None` under each other value.
    pub fn account_id(&self) -> Option<&str> {
        match self {
            FeatureOverride::Account(id) => Some(id),
            FeatureOverride::Inherit | FeatureOverride::NoAccount => None,
        }
    }
}

/// A key's overrides, one per feature.
pub type KeyFeatureAccounts = PerFeature<FeatureOverride>;

impl KeyFeatureAccounts {
    fn accounts(&self) -> impl Iterator<Item = &str> {
        Feature::ALL
            .into_iter()
            .filter_map(|feature| self.get(feature).account_id())
    }
}

impl FromSql for KeyFeatureAccounts {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let words: BTreeMap<String, Option<String>> = json_from_sql(value)?;
        let mut overrides = KeyFeatureAccounts::default();
        for (word, account) in words {
            let value = account.map_or(FeatureOverride::NoAccount, FeatureOverride::Account);
            overrides.set(stored_feature(&word)?, value);
        }
        Ok(overrides)
    }
}

impl ToSql for KeyFeatureAccounts {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        let words: BTreeMap<&str, Option<&str>> = Feature::ALL
            .into_iter()
            .filter_map(|feature| match self.get(feature) {
                FeatureOverride::Account(id) => Some((feature.as_str(), Some(id.as_str()))),
                FeatureOverride::Inherit => None,
                FeatureOverride::NoAccount => Some((feature.as_str(), None)),
            })
            .collect();
        json_to_sql(&words)
    }
}

/// A stored feature word this build does not spell fails the read of its row, as `unknown_word` does for a word
/// column, rather than drop a selection the build cannot read.
fn stored_feature(word: &str) -> Result<Feature, FromSqlError> {
    Feature::parse(word).ok_or_else(|| word_error(word))
}

#[derive(Clone, Debug)]
pub struct PoolRow {
    pub id: String,
    pub label: String,
    pub enabled: bool,
    pub strategy: Strategy,
    pub affinity_ttl_seconds: u64,
    pub overage_policy: OveragePolicy,
    /// The 5-hour window's fraction: the shedding trigger's ceiling and the runway ceiling of every move and
    /// placement on that window.
    pub five_hour_ceiling: f64,
    /// The same fraction for the 7-day window and each model week.
    pub weekly_ceiling: f64,
    pub protect_fable_allowance: ProtectFableAllowance,
    pub model_rules: Vec<ModelRule>,
    pub keepalive_json: String,
    pub body_capture_hours: u32,
    /// Order the selection set by account kind before priority; the operator's answer alone.
    pub prefer_subscription: bool,
    pub shedding: Shedding,
    pub failover: Failover,
    pub slow_down: SlowDown,
    pub cache_ttl_json: String,
    pub cache_diagnostics: bool,
    pub thinking_diagnostics: bool,
    pub feature_accounts: PoolFeatureAccounts,
    pub affinity: Affinity,
    /// How many times this id has held a pool. A deletion leaves the count behind in a tombstone and a pool created
    /// again under the id starts one above it, so an edit read from the deleted pool cannot land on its replacement.
    pub incarnation: u64,
    pub created_at: i64,
    pub updated_at: i64,
}

impl PoolRow {
    /// The shipped defaults the store can name, under `id` with an empty label, incarnation 1 and the zero stamps
    /// the insert replaces: a caller sets the fields it names, so a field added to or removed from the row touches
    /// this one site.
    pub fn new(id: &str) -> PoolRow {
        PoolRow {
            id: id.into(),
            label: String::new(),
            enabled: true,
            strategy: Strategy::Pace,
            affinity_ttl_seconds: 3600,
            overage_policy: OveragePolicy::PreferPlan,
            five_hour_ceiling: DEFAULT_FIVE_HOUR_CEILING,
            weekly_ceiling: DEFAULT_WEEKLY_CEILING,
            protect_fable_allowance: ProtectFableAllowance::Off,
            model_rules: Vec::new(),
            keepalive_json: "{}".into(),
            body_capture_hours: 0,
            prefer_subscription: true,
            shedding: Shedding::default(),
            failover: Failover::default(),
            slow_down: SlowDown::default(),
            cache_ttl_json: "{}".into(),
            cache_diagnostics: false,
            thinking_diagnostics: false,
            feature_accounts: PoolFeatureAccounts::default(),
            affinity: Affinity::default(),
            incarnation: 1,
            created_at: 0,
            updated_at: 0,
        }
    }

    /// `new`'s row with the label set to `id`, for a test that overrides the fields its case is about.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_tests(id: &str) -> PoolRow {
        PoolRow {
            label: id.into(),
            ..PoolRow::new(id)
        }
    }
}

#[derive(Clone, Debug)]
pub struct PoolMember {
    pub pool_id: String,
    pub account_id: String,
    pub priority: u32,
    /// `None` is no budget over that period; a member may carry one, both, or neither.
    pub budget_daily_usd: Option<f64>,
    pub budget_monthly_usd: Option<f64>,
}

impl PoolMember {
    /// The budget over `period`, if the member carries one.
    pub fn budget(&self, period: BudgetPeriod) -> Option<f64> {
        match period {
            BudgetPeriod::Day => self.budget_daily_usd,
            BudgetPeriod::Month => self.budget_monthly_usd,
        }
    }

    /// Every budget the member carries, with its period, `Day` before `Month`.
    pub fn budgets(&self) -> impl Iterator<Item = (BudgetPeriod, f64)> + '_ {
        BudgetPeriod::ALL
            .into_iter()
            .filter_map(|period| self.budget(period).map(|budget| (period, budget)))
    }

    pub fn budgeted(&self) -> bool {
        self.budgets().next().is_some()
    }
}

/// What `set_pool_members` writes for one member: its priority beside its own account and spend budgets, so a
/// caller cannot set one without the others.
#[derive(Clone, Debug, PartialEq)]
pub struct MemberWrite {
    pub account_id: String,
    pub priority: u32,
    pub budget_daily_usd: Option<f64>,
    pub budget_monthly_usd: Option<f64>,
}

/// The companion routes a key may use. A new key holds every permission, so a companion works with no setup.
#[derive(Clone, Copy, Debug)]
pub struct CompanionPermissions {
    pub allowance: bool,
    pub keepalive: bool,
}

impl Default for CompanionPermissions {
    fn default() -> Self {
        CompanionPermissions {
            allowance: true,
            keepalive: true,
        }
    }
}

text_enum! {
    plain
    /// The word that names one of `CompanionPermissions` in the stored list and in the admin API.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum CompanionPermission {
        Allowance => "allowance",
        Keepalive => "keepalive",
    }
}

impl CompanionPermissions {
    /// The set the words name. `Err` carries the first word outside `CompanionPermission::WORDS`, and a repeated
    /// word is read once.
    pub fn from_words(words: &[String]) -> Result<CompanionPermissions, String> {
        let mut set = CompanionPermissions {
            allowance: false,
            keepalive: false,
        };
        for word in words {
            match CompanionPermission::parse(word) {
                Some(CompanionPermission::Allowance) => set.allowance = true,
                Some(CompanionPermission::Keepalive) => set.keepalive = true,
                None => return Err(word.clone()),
            }
        }
        Ok(set)
    }

    /// The words of the permissions that are on, in `CompanionPermission::WORDS` order.
    pub fn words(self) -> Vec<&'static str> {
        [
            (CompanionPermission::Allowance, self.allowance),
            (CompanionPermission::Keepalive, self.keepalive),
        ]
        .into_iter()
        .filter_map(|(permission, on)| on.then_some(permission.as_str()))
        .collect()
    }
}

impl FromSql for CompanionPermissions {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let words: Vec<String> = json_from_sql(value)?;
        CompanionPermissions::from_words(&words).map_err(|word| word_error(&word))
    }
}

impl ToSql for CompanionPermissions {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        json_to_sql(&self.words())
    }
}

#[derive(Clone, Debug)]
pub struct ApiKeyRow {
    pub id: String,
    pub label: String,
    pub notes: Option<String>,
    pub pool_id: String,
    pub enabled: bool,
    pub revoked_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub model_rules: Vec<ModelRule>,
    pub model_rules_mode: RulesMode,
    /// Whether `GET /v1/models` under this key lists an `id[1m]` twin beside every long-context model.
    pub long_context_twins: bool,
    pub companion_permissions: CompanionPermissions,
    pub body_capture_hours: Option<u32>,
    pub secret_digest: Vec<u8>,
    pub prefix: String,
    /// How many times this id has held a key. A deletion leaves the count behind in a tombstone and a key created
    /// again under the id starts one above it, so an edit read from the deleted key cannot land on its replacement.
    pub incarnation: u64,
    pub created_at: i64,
    /// The row's last write: the create, an edit, a rotation or a revocation, never a use's `last_used_at`. The
    /// create stamps `created_at`; every later write stamps the clock or one past the stored stamp, whichever is
    /// later, so two writes inside one millisecond never share a stamp and an edit fenced on it is exact.
    pub updated_at: i64,
    pub rotated_at: Option<i64>,
    pub last_used_at: Option<i64>,
    /// When the secret a rotation retired last authenticated; cleared by the next rotation.
    pub retired_secret_last_used_at: Option<i64>,
    pub feature_accounts: KeyFeatureAccounts,
}

/// A named list of conditions a request is checked against before any account is selected, defined once and
/// attached to the pools and keys it guards.
#[derive(Clone, Debug, PartialEq)]
pub struct GuardrailRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub mode: GuardrailMode,
    pub action: GuardrailAction,
    /// Every condition must hold for the guardrail to match.
    pub conditions: Vec<Condition>,
    /// The preset the row was created from with its version, so the console can tell an older copy from the
    /// version the binary ships.
    pub preset: Option<PresetStamp>,
    /// How many times this id has held a guardrail. A deletion leaves the count behind in a tombstone and a
    /// guardrail created again under the id starts one above it, so an edit read from the deleted row cannot land
    /// on its replacement.
    pub incarnation: u64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// The preset a guardrail was created from and the preset's version its conditions were copied at, set together.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PresetStamp {
    pub id: String,
    pub version: u32,
}

/// What a guardrail is attached to. One table holds both kinds under a kind word, since a pool's list and a key's
/// list are one shape with one writer.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum AttachmentSubject {
    Key(String),
    Pool(String),
}

text_enum! {
    /// The kind of subject an attachment names, stored under the words `key` and `pool`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub enum SubjectKind {
        Key => "key",
        Pool => "pool",
    }
}

impl SubjectKind {
    fn table(self) -> &'static str {
        match self {
            SubjectKind::Key => "api_keys",
            SubjectKind::Pool => "pools",
        }
    }

    fn missing(self, id: String) -> StoreError {
        match self {
            SubjectKind::Key => StoreError::KeyNotFound(id),
            SubjectKind::Pool => StoreError::PoolNotFound(id),
        }
    }

    fn subject(self, id: String) -> AttachmentSubject {
        match self {
            SubjectKind::Key => AttachmentSubject::Key(id),
            SubjectKind::Pool => AttachmentSubject::Pool(id),
        }
    }
}

impl AttachmentSubject {
    pub fn kind(&self) -> SubjectKind {
        match self {
            AttachmentSubject::Key(_) => SubjectKind::Key,
            AttachmentSubject::Pool(_) => SubjectKind::Pool,
        }
    }

    pub fn id(&self) -> &str {
        match self {
            AttachmentSubject::Key(id) | AttachmentSubject::Pool(id) => id,
        }
    }
}

/// One guardrail on one subject, at its place in that subject's order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardrailAttachment {
    pub guardrail_id: String,
    pub subject: AttachmentSubject,
    pub position: u32,
}

/// The most guardrails one pool's list holds and one key runs (its pool's and its own, one on both counted once), so
/// one request's walk stays bounded and a key created in any pool inherits at most this many.
pub const GUARDRAIL_BOUND: usize = 64;

#[derive(Clone, Debug)]
pub struct RegistryChange {
    pub id: u64,
    pub at: i64,
    pub actor: String,
    pub kind: String,
    pub target: String,
    pub diff_json: String,
}

/// How long a rotated key's previous secret keeps authenticating; the console's rotation dialog promises this
/// window to running sessions.
pub const ROTATION_GRACE_MS: i64 = 15 * 60_000;

/// A secret a rotation retired, accepted for its key until `expires_at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetiredSecret {
    pub key_id: String,
    pub secret_digest: Vec<u8>,
    pub prefix: String,
    pub retired_at: i64,
    pub expires_at: i64,
}

/// What the engine knows about an account's paid term: the profile's start and trial end, the operator's
/// cancellation with the end it stages, and the class the stored profile names.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionTerm {
    pub account_id: String,
    pub since: Option<i64>,
    pub trial_ends_at: Option<i64>,
    pub cancellation: Cancellation,
    /// The profile's rate-limit tier, which prices the router's own use of the account's windows where `plan` is one
    /// the cost table prices.
    pub tier: Option<String>,
    /// The class of a usage-based Enterprise seat: the tier `default_claude_zero`, or the stored document's
    /// `organization.seat_tier` `enterprise_usage_based`. Derived at every load from the stored tier and document,
    /// never stored, false for an `api_key` account and for a seat that keeps plan windows.
    pub usage_based: bool,
    /// The plan the stored profile resolves to, one word: `free`, `pro`, `max_5x`, `max_20x`, `max`, `team`,
    /// `enterprise` or `usage_based`, `None` while no stored document and no tier the table names stand. Derived at
    /// every load by `plan_of` beside `usage_based`, never stored. The console labels `max_20x` Ultra, `max_5x` Max and
    /// `max` Max (tier unknown).
    pub plan: Option<String>,
    /// When a profile read found the account's organization holding no plan, epoch milliseconds, `None` while a plan
    /// stands. The engine reads it as an end that has passed.
    pub plan_ended_at: Option<i64>,
}

/// The one derivation of the class, shared by the registry load and `Store::subscription_term`.
pub fn usage_based_of(tier: Option<&str>, profile: Option<&serde_json::Value>) -> bool {
    tier == Some("default_claude_zero")
        || profile.is_some_and(|document| {
            document["organization"]["seat_tier"] == "enterprise_usage_based"
        })
}

/// The organization type that a profile reads once its account holds no plan.
const FREE_ORGANIZATION_TYPE: &str = "claude_free";

/// The one resolution of the plan, shared by the registry load and `Store::subscription_term`: the usage-based class
/// above both, then the document's `organization.organization_type`, then the rate-limit tier alone.
pub fn plan_of(
    organization_type: Option<&str>,
    tier: Option<&str>,
    usage_based: bool,
) -> Option<&'static str> {
    if usage_based {
        return Some("usage_based");
    }
    let by_tier = match tier {
        Some("default_claude_ai") => Some("pro"),
        Some("default_claude_max_5x") => Some("max_5x"),
        Some("default_claude_max_20x") => Some("max_20x"),
        Some("default_claude_zero") => Some("usage_based"),
        _ => None,
    };
    match organization_type {
        Some(FREE_ORGANIZATION_TYPE) => Some("free"),
        Some("claude_pro") => Some("pro"),
        Some("claude_team") => Some("team"),
        Some("claude_enterprise") => Some("enterprise"),
        Some("claude_max") => Some(match tier {
            Some("default_claude_max_5x") => "max_5x",
            Some("default_claude_max_20x") => "max_20x",
            _ => "max",
        }),
        _ => by_tier,
    }
}

/// The stored document's `organization.organization_type`, `None` without a document or the member.
pub(crate) fn organization_type_of(profile: Option<&serde_json::Value>) -> Option<&str> {
    profile.and_then(|document| document["organization"]["organization_type"].as_str())
}

/// Whether the profile document names an organization with no plan, the type an ended subscription's profile reads.
/// The poll flags an account by it, and the pairing confirm keeps the flag by it.
pub fn reports_no_plan(profile: &serde_json::Value) -> bool {
    organization_type_of(Some(profile)) == Some(FREE_ORGANIZATION_TYPE)
}

#[derive(Clone, Debug, Default)]
pub struct RegistryLoad {
    pub accounts: Vec<crate::AccountRow>,
    /// The generation of each account's credential, for accounts that hold one. The snapshot carries it so a
    /// verdict about a replaced credential can be told from a current one without reading the store.
    pub credential_generations: Vec<(String, u64)>,
    /// Ordered by kind, subject and position, so each subject's list reads in the order it runs.
    pub guardrail_attachments: Vec<GuardrailAttachment>,
    pub guardrails: Vec<GuardrailRow>,
    pub keys: Vec<ApiKeyRow>,
    pub members: Vec<PoolMember>,
    pub pools: Vec<PoolRow>,
    pub retired_secrets: Vec<RetiredSecret>,
    /// Live keys whose id an earlier, deleted key held, by id: an incarnation past 1, which the delete's tombstone
    /// hands the next holder. The earlier holder's rollup rows from before the ledger carried a generation sit at
    /// generation 0 under the same id, so the startup stamp starts such a key's own rows at its creation rather
    /// than claiming every unstamped row of the id.
    pub reused_key_ids: Vec<String>,
    pub terms: Vec<SubscriptionTerm>,
}

/// The guardrails, their attachments and the pools' and keys' labels: what a list rendering attachments reads, off
/// one transaction so the four agree, without the rest of the registry load.
#[derive(Clone, Debug, Default)]
pub struct GuardrailIndex {
    /// Ordered as `RegistryLoad::guardrail_attachments`.
    pub guardrail_attachments: Vec<GuardrailAttachment>,
    pub guardrails: Vec<GuardrailRow>,
    /// Each pool's and key's label.
    pub labels: Vec<(AttachmentSubject, String)>,
}

/// Everything an account edit changes, staged so the admin route can run discovery and then commit every field in
/// one transaction.
#[derive(Clone, Copy, Debug)]
pub struct AccountUpdate<'a> {
    pub id: &'a str,
    /// The revision the edit was built from. The commit only lands while the row still carries it, so two edits
    /// built from one read cannot both land, and an endpoint and a secret nothing checked together never combine.
    pub expected_revision: u64,
    /// The incarnation the edit was built from. A slot deleted and created again under the same id restarts its
    /// revision and lifecycle generation at 1, so only this tells the replacement from the row the edit read.
    pub incarnation: u64,
    pub lifecycle_generation: u64,
    pub label: &'a str,
    pub secret: Option<&'a Secret>,
    /// The staged state with who moves it. `None` leaves both the state and its word.
    pub state: Option<(AccountState, StateCause)>,
    pub at: i64,
    pub actor: &'a str,
    /// The staged `enabled` flag; `None` leaves it.
    pub enabled: Option<bool>,
    /// The staged cancellation. `None` leaves the flag and the end both.
    pub cancellation: Option<Cancellation>,
}

/// The suffix that names a model's long-context twin, which the routing key folds away.
pub const LONG_CONTEXT_SUFFIX: &str = "[1m]";

/// The routing key of a served model: lowercase with one trailing `[1m]` removed, the same fold the relay applies
/// to a request's `model`.
pub fn canonical_id(upstream_id: &str) -> String {
    let lowered = upstream_id.to_ascii_lowercase();
    lowered
        .strip_suffix(LONG_CONTEXT_SUFFIX)
        .unwrap_or(&lowered)
        .to_string()
}

/// What every secret the router issues for its own API keys starts with.
pub const KEY_SECRET_PREFIX: &str = "phoebis-";

/// The display prefix of a secret: what an operator sees in a list next to a key that is never shown again.
pub fn key_prefix(secret: &str) -> String {
    secret
        .strip_prefix(KEY_SECRET_PREFIX)
        .unwrap_or(secret)
        .chars()
        .take(8)
        .collect()
}

pub(crate) fn record_change(
    tx: &Transaction<'_>,
    at: i64,
    actor: &str,
    kind: &str,
    target: &str,
    diff_json: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO registry_changes (at, actor, kind, target, diff_json) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![at, actor, kind, target, diff_json],
    )?;
    Ok(())
}

fn row_exists(conn: &rusqlite::Connection, table: &str, id: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE id = ?1"),
        params![id],
        |r| r.get::<_, i64>(0),
    )? > 0)
}

pub(crate) fn is_constraint(error: &rusqlite::Error) -> bool {
    error.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
}

/// A create's refused insert as its caller reads it: `IdTaken` when a constraint refused the row and a row stands
/// under its id, since the route's own check reads outside the transaction and another create can land between, and
/// `unclaimed`'s answer when no row does. Any other error, a read's before the insert among them, passes through as
/// it came.
fn create_failure(
    tx: &Transaction<'_>,
    table: &str,
    id: &str,
    error: StoreError,
    unclaimed: impl FnOnce(rusqlite::Error) -> StoreError,
) -> StoreError {
    match error {
        StoreError::Sqlite(error) if is_constraint(&error) => match row_exists(tx, table, id) {
            Ok(true) => StoreError::IdTaken(id.to_string()),
            Ok(false) => unclaimed(error),
            Err(probe) => probe,
        },
        other => other,
    }
}

/// The stamp a fenced row takes on its next write: one past `previous` when the clock has not moved, so a write
/// inside the millisecond of the stamp it fenced on still moves it, and an edit read before it cannot pass.
fn stamp_past(now: i64, previous: i64) -> i64 {
    now.max(previous.saturating_add(1))
}

/// Moves a fenced row's stamp past its current one, so a save opened before this write presents a token the row
/// no longer carries and is refused as stale. `at` is the writing side's own stamp.
fn stamp_subject(tx: &Transaction<'_>, table: &str, id: &str, at: i64) -> Result<(), StoreError> {
    tx.execute(
        &format!("UPDATE {table} SET updated_at = MAX(?2, updated_at + 1) WHERE id = ?1"),
        params![id, at],
    )?;
    Ok(())
}

/// Refuses a selection that names an id no account holds, which a later account under the id would take over, or an
/// account with no claude.ai token. It reads inside the write's transaction, so a deletion cannot land between the
/// read and the write. The account's pool is no part of it, since any OAuth account of the router may serve a
/// feature.
fn check_feature_accounts<'a>(
    tx: &Transaction<'_>,
    accounts: impl Iterator<Item = &'a str>,
) -> Result<(), StoreError> {
    for id in accounts {
        match account_kind_in(tx, id)? {
            Some(AccountKind::Oauth) => {}
            Some(AccountKind::ApiKey) => {
                return Err(StoreError::FeatureAccountNotOauth(id.to_string()))
            }
            None => return Err(StoreError::FeatureAccountNotFound(id.to_string())),
        }
    }
    Ok(())
}

/// A selection the deletion of its account set to none. The derived order is the fields' order, so a sort lists the
/// change row's entries by the owner, keys before pools as `SubjectKind` declares them, then its id, then the feature.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ClearedSelection {
    pub owner: SubjectKind,
    pub owner_id: String,
    pub feature: Feature,
}

/// Sets each pool selection and each key override that names the deleted `account_id` to none, on the deletion's
/// transaction, and answers what it set, sorted. A key's override becomes none and never inherit, which would act
/// under an account the operator did not choose for the key. Each row it writes takes a stamp past its own, so a
/// dialog read before the deletion cannot save the old selection onto an account created again under the id.
pub(crate) fn clear_feature_accounts(
    tx: &Transaction<'_>,
    account_id: &str,
    at: i64,
) -> Result<Vec<ClearedSelection>, StoreError> {
    let mut cleared = Vec::new();
    clear_in(
        tx,
        SubjectKind::Pool,
        at,
        &mut cleared,
        |selection: &mut PoolFeatureAccounts, feature| {
            let named = selection.get(feature).as_deref() == Some(account_id);
            if named {
                selection.set(feature, None);
            }
            named
        },
    )?;
    let deleted = FeatureOverride::Account(account_id.to_string());
    clear_in(
        tx,
        SubjectKind::Key,
        at,
        &mut cleared,
        |overrides: &mut KeyFeatureAccounts, feature| {
            let named = overrides.get(feature) == &deleted;
            if named {
                overrides.set(feature, FeatureOverride::NoAccount);
            }
            named
        },
    )?;
    cleared.sort();
    Ok(cleared)
}

/// One owner's half of `clear_feature_accounts`: `clear` sets one feature of a row to none and answers whether it did.
/// A row changes only where it did, so a row with nothing cleared is neither written nor stamped.
fn clear_in<T: FromSql + ToSql>(
    tx: &Transaction<'_>,
    owner: SubjectKind,
    at: i64,
    cleared: &mut Vec<ClearedSelection>,
    clear: impl Fn(&mut T, Feature) -> bool,
) -> Result<(), StoreError> {
    let table = owner.table();
    let rows = tx
        .prepare(&format!(
            "SELECT id, feature_accounts_json FROM {table} WHERE feature_accounts_json != '{{}}'"
        ))?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, T>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, mut selections) in rows {
        let before = cleared.len();
        for feature in Feature::ALL {
            if clear(&mut selections, feature) {
                cleared.push(ClearedSelection {
                    owner,
                    owner_id: id.clone(),
                    feature,
                });
            }
        }
        if cleared.len() > before {
            tx.execute(
                &format!("UPDATE {table} SET feature_accounts_json = ?2 WHERE id = ?1"),
                params![id, selections],
            )?;
            stamp_subject(tx, table, &id, at)?;
        }
    }
    Ok(())
}

/// A JSON text column decoded as its row is read: a malformed value fails the read of its row, as an unknown word does.
pub(crate) fn json_column<T: serde::de::DeserializeOwned>(
    r: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<T> {
    json_text(&r.get::<_, String>(idx)?, idx)
}

/// A nullable JSON text column decoded as its row is read, its fault naming its own column.
pub(crate) fn optional_json_column<T: serde::de::DeserializeOwned>(
    r: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<Option<T>> {
    r.get::<_, Option<String>>(idx)?
        .map(|raw| json_text(&raw, idx))
        .transpose()
}

fn json_text<T: serde::de::DeserializeOwned>(raw: &str, idx: usize) -> rusqlite::Result<T> {
    serde_json::from_str(raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn json_from_sql<T: serde::de::DeserializeOwned>(value: ValueRef<'_>) -> FromSqlResult<T> {
    serde_json::from_str(value.as_str()?).map_err(|e| FromSqlError::Other(Box::new(e)))
}

fn json_to_sql<T: Serialize>(value: &T) -> rusqlite::Result<ToSqlOutput<'static>> {
    serde_json::to_string(value)
        .map(ToSqlOutput::from)
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

/// `unknown_word`'s fault for a `FromSql` impl, which names no column since rusqlite adds it.
fn word_error(word: &str) -> FromSqlError {
    FromSqlError::Other(crate::unknown_word_error(word))
}

/// The pool columns the insert and the update write, in the order `pool_params!` binds them. `POOL_SELECT` reads
/// them too.
///
/// The column `auto_mode_server` of `pools` and of `api_keys` stays out of every statement here: an insert leaves it
/// at its default and an update leaves it as it stands, so a release up to 0.4.1 that opens the registry again reads
/// each pool's and key's setting as it stood.
macro_rules! pool_columns {
    () => {
        "id, label, enabled, strategy, affinity_ttl_seconds, overage_policy, five_hour_ceiling, model_rules_json, \
         keepalive_json, body_capture_hours, prefer_subscription, shed_cap, burn_average_seconds, shed_dwell_seconds, \
         load_shedding, migrate_when_spent, warm_sessions, retry_in_place_seconds, in_flight_cap, \
         overage_move_grace_minutes, wind_down_minutes, cache_ttl_json, cache_diagnostics, affinity_mode, \
         subagent_placement, session_placement, min_shared_prefix_tokens, slow_down, slow_down_stretch_seconds, \
         slow_down_hold_seconds, return_to_plan, return_to_plan_dwell_seconds, thinking_diagnostics, weekly_ceiling, \
         protect_fable_allowance, feature_accounts_json"
    };
}

/// The binds `?1` to `?9` the guardrail insert and the guardrail update share, in their column order, then each
/// statement's own tail.
macro_rules! guardrail_params {
    ($row:ident, $($tail:expr),+ $(,)?) => {
        params![
            $row.id,
            $row.name,
            $row.description,
            $row.enabled,
            $row.mode.as_str(),
            $row.action.as_str(),
            serde_json::to_string(&$row.conditions)?,
            $row.preset.as_ref().map(|preset| preset.id.as_str()),
            $row.preset.as_ref().map(|preset| preset.version),
            $($tail),+
        ]
    };
}

/// The binds the pool insert and the pool update share, in their column order, then each statement's own tail.
macro_rules! pool_params {
    ($row:ident, $($tail:expr),+ $(,)?) => {
        params![
            $row.id,
            $row.label,
            $row.enabled,
            $row.strategy,
            $row.affinity_ttl_seconds as i64,
            $row.overage_policy,
            $row.five_hour_ceiling,
            serde_json::to_string(&$row.model_rules)?,
            $row.keepalive_json,
            $row.body_capture_hours,
            $row.prefer_subscription,
            $row.shedding.shed_cap,
            $row.shedding.burn_average_seconds as i64,
            $row.shedding.shed_dwell_seconds as i64,
            $row.shedding.load_shedding,
            $row.shedding.migrate_when_spent,
            $row.shedding.warm_sessions,
            $row.failover.retry_in_place_seconds as i64,
            $row.failover.in_flight_cap,
            $row.failover.overage_move_grace_minutes,
            $row.failover.wind_down_minutes,
            $row.cache_ttl_json,
            $row.cache_diagnostics,
            $row.affinity.mode,
            $row.affinity.subagent_placement,
            $row.affinity.session_placement,
            $row.affinity.min_shared_prefix_tokens as i64,
            $row.slow_down.slow_down,
            $row.slow_down.slow_down_stretch_seconds,
            $row.slow_down.slow_down_hold_seconds,
            $row.failover.return_to_plan,
            $row.failover.return_to_plan_dwell_seconds,
            $row.thinking_diagnostics,
            $row.weekly_ceiling,
            $row.protect_fable_allowance,
            $row.feature_accounts,
            $($tail),+
        ]
    };
}

impl Store {
    pub fn load_registry(&self) -> Result<RegistryLoad, StoreError> {
        #[cfg(any(test, feature = "debug-hooks"))]
        self.enter_load();
        #[cfg(any(test, feature = "debug-hooks"))]
        crate::injected_failure(&self.hooks.fail_next_load, "injected load failure")?;
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction()?;
        let load = RegistryLoad {
            accounts: crate::accounts::all_accounts(&tx)?,
            credential_generations: tx
                .prepare(
                    "SELECT a.id, COALESCE(c.generation, k.generation) FROM accounts a \
                     LEFT JOIN credentials c ON c.account_id = a.id \
                     LEFT JOIN api_key_secrets k ON k.account_id = a.id \
                     WHERE c.generation IS NOT NULL OR k.generation IS NOT NULL",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            guardrail_attachments: all_guardrail_attachments(&tx)?,
            guardrails: all_guardrails(&tx)?,
            keys: all_keys(&tx)?,
            members: all_members(&tx)?,
            pools: all_pools(&tx)?,
            retired_secrets: tx
                .prepare(
                    "SELECT key_id, secret_digest, prefix, retired_at, expires_at FROM api_key_retired_secrets",
                )?
                .query_map([], |r| {
                    Ok(RetiredSecret {
                        key_id: r.get(0)?,
                        secret_digest: r.get(1)?,
                        prefix: r.get(2)?,
                        retired_at: r.get(3)?,
                        expires_at: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            reused_key_ids: tx
                .prepare("SELECT id FROM api_keys WHERE incarnation > 1 ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?,
            terms: tx
                .prepare_cached(&crate::accounts::ALL_TERMS)?
                .query_map([], crate::accounts::row_to_term)?
                .collect::<rusqlite::Result<Vec<_>>>()?,
        };
        tx.commit()?;
        Ok(load)
    }

    pub fn guardrail_index(&self) -> Result<GuardrailIndex, StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction()?;
        let mut labels = Vec::new();
        for kind in SubjectKind::ALL {
            let mut stmt = tx.prepare(&format!("SELECT id, label FROM {}", kind.table()))?;
            let rows = stmt.query_map([], |r| Ok((kind.subject(r.get(0)?), r.get(1)?)))?;
            labels.extend(rows.collect::<rusqlite::Result<Vec<_>>>()?);
        }
        let index = GuardrailIndex {
            guardrail_attachments: all_guardrail_attachments(&tx)?,
            guardrails: all_guardrails(&tx)?,
            labels,
        };
        tx.commit()?;
        Ok(index)
    }

    pub fn pools(&self) -> Result<Vec<PoolRow>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        all_pools(&conn)
    }

    /// Every pool's members, the list `load_registry` reads, for a caller that needs no other part of the load.
    pub fn all_pool_members(&self) -> Result<Vec<PoolMember>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        all_members(&conn)
    }

    pub fn pool(&self, id: &str) -> Result<Option<PoolRow>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        conn.query_row(
            &format!("{POOL_SELECT} WHERE id = ?1"),
            params![id],
            row_to_pool,
        )
        .optional()
        .map_err(StoreError::from)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn insert_pool(&self, row: &PoolRow, actor: &str) -> Result<PoolRow, StoreError> {
        self.insert_pool_with_members(row, None, actor)
    }

    /// The pool row and its members under one `BEGIN IMMEDIATE`: a refused member (a duplicate, an unknown
    /// account, an account in another pool) leaves no row. Answers the committed row: the incarnation is taken inside
    /// the transaction, so the caller's row cannot know it, and the stamps are the store's own.
    pub fn insert_pool_with_members(
        &self,
        row: &PoolRow,
        members: Option<&[MemberWrite]>,
        actor: &str,
    ) -> Result<PoolRow, StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = self.now_ms();
        let incarnation = crate::accounts::next_incarnation_in(&tx, Tombstones::Pool, &row.id)?;
        check_feature_accounts(&tx, row.feature_accounts.accounts())?;
        tx.execute(&POOL_INSERT, pool_params!(row, now, incarnation as i64))
            .map_err(|error| {
                create_failure(&tx, "pools", &row.id, error.into(), StoreError::from)
            })?;
        record_change(
            &tx,
            now,
            actor,
            "pool_created",
            &row.id,
            &pool_fields(row).to_string(),
        )?;
        if let Some(members) = members {
            set_pool_members_in(&tx, &row.id, members, now, actor)?;
        }
        let written = tx.query_row(
            &format!("{POOL_SELECT} WHERE id = ?1"),
            params![row.id],
            row_to_pool,
        )?;
        tx.commit()?;
        Ok(written)
    }

    /// The policy write fenced on the `updated_at` the caller read: `Stale` when another write moved the row since.
    #[cfg(any(test, feature = "test-support"))]
    pub fn update_pool(
        &self,
        row: &PoolRow,
        expected_updated_at: i64,
        actor: &str,
    ) -> Result<i64, StoreError> {
        self.update_pool_with_members(row, expected_updated_at, None, actor)
    }

    /// The policy and the members under one transaction, fenced on the `updated_at` the handler read and on `row`'s
    /// incarnation, so an edit read from a deleted pool never lands on one created again under its id. Answers the
    /// stamp written, which the next fenced edit reads, or the stamp read where the save changes nothing, since the
    /// stamp moves only with a write.
    #[cfg(any(test, feature = "test-support"))]
    pub fn update_pool_with_members(
        &self,
        row: &PoolRow,
        expected_updated_at: i64,
        members: Option<&[MemberWrite]>,
        actor: &str,
    ) -> Result<i64, StoreError> {
        self.update_pool_with_members_and_guardrails(row, expected_updated_at, members, None, actor)
    }

    /// The pool write with the pool's guardrail list, replaced whole in the given order when `Some`. A write moves the
    /// pool's stamp, and so does the stamp of every guardrail whose membership in the list changed, so a guardrail save
    /// opened before the change is refused rather than restoring a detached pool. A save that changes no field, no
    /// policy, no member and no guardrail writes nothing and answers the stamp read, since the stamp moves only with a
    /// write.
    pub fn update_pool_with_members_and_guardrails(
        &self,
        row: &PoolRow,
        expected_updated_at: i64,
        members: Option<&[MemberWrite]>,
        guardrails: Option<&[String]>,
        actor: &str,
    ) -> Result<i64, StoreError> {
        #[cfg(any(test, feature = "debug-hooks"))]
        self.park_on_pool_write_hold();
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = tx
            .query_row(
                &format!("{POOL_SELECT} WHERE id = ?1"),
                params![row.id],
                row_to_pool,
            )
            .optional()?
            .ok_or_else(|| StoreError::PoolNotFound(row.id.clone()))?;
        let mut pairs = changed(&pool_fields(&before), &pool_fields(row));
        if let Some(ids) = guardrails {
            let held = subject_guardrails(&tx, SubjectKind::Pool, &row.id)?;
            with_guardrails_change(&mut pairs, &held, ids);
        }
        let pairs_changed = !pairs.is_empty();
        // The policy's members ride the pairs. The compare reads both texts parsed, so a key order or a whitespace
        // alone writes nothing. Two texts that both fail to parse count as no change, and no route writes such a text.
        let policy_changed = parsed(&before.keepalive_json) != parsed(&row.keepalive_json);
        let members_changed = match members {
            Some(members) => stored_members(&tx, &row.id)? != members,
            None => false,
        };
        if !pairs_changed && !policy_changed && !members_changed {
            // The `UPDATE`'s fence with no write: a moved revision is a write the stale comparison reads, so a save
            // that changes nothing answers the stamp it read.
            if before.updated_at != expected_updated_at || before.incarnation != row.incarnation {
                return Err(StoreError::Stale);
            }
            return Ok(before.updated_at);
        }
        let at = stamp_past(self.now_ms(), expected_updated_at);
        let updated = tx.execute(
            &POOL_UPDATE,
            pool_params!(row, at, expected_updated_at, row.incarnation as i64),
        )?;
        // The row stands, read above, so a fence that matched nothing means another write moved it.
        if updated == 0 {
            return Err(StoreError::Stale);
        }
        // Behind the fence, so a save read before an account's deletion answers stale rather than naming the id the
        // deletion cleared. A refusal here drops the transaction with the statement above.
        check_feature_accounts(&tx, row.feature_accounts.accounts())?;
        // A save that changed the member list alone records that list's row and no empty pool edit beside it.
        if pairs_changed || policy_changed {
            let diff = serde_json::Value::Object(pairs).to_string();
            record_change(&tx, at, actor, "pool_updated", &row.id, &diff)?;
        }
        if let Some(members) = members {
            set_pool_members_in(&tx, &row.id, members, at, actor)?;
        }
        if let Some(ids) = guardrails {
            set_subject_guardrails_in(&tx, &AttachmentSubject::Pool(row.id.clone()), ids, at)?;
            check_guardrail_bounds(&tx, &BTreeSet::from([row.id.clone()]))?;
        }
        tx.commit()?;
        Ok(at)
    }

    pub fn delete_pool(&self, id: &str, actor: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let keys: i64 = tx.query_row(
            "SELECT COUNT(*) FROM api_keys WHERE pool_id = ?1",
            params![id],
            |r| r.get(0),
        )?;
        // A key without a pool has nowhere to route, so the pool outlives its keys rather than orphaning them.
        if keys > 0 {
            return Err(StoreError::PoolInUse(id.to_string()));
        }
        if !delete_and_bury(&tx, "pools", Tombstones::Pool, id)? {
            return Err(StoreError::PoolNotFound(id.to_string()));
        }
        tx.execute(
            "DELETE FROM guardrail_attachments WHERE subject_kind = ?1 AND subject_id = ?2",
            params![SubjectKind::Pool, id],
        )?;
        record_change(&tx, self.now_ms(), actor, "pool_deleted", id, "{}")?;
        tx.commit()?;
        Ok(())
    }

    pub fn pool_members(&self, pool_id: &str) -> Result<Vec<PoolMember>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        let mut stmt = conn.prepare(&format!(
            "{MEMBER_SELECT} WHERE pool_id = ?1 ORDER BY priority, account_id"
        ))?;
        let rows = stmt.query_map(params![pool_id], row_to_member)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StoreError::from)
    }

    /// Answers the pool's `updated_at`: the stamp written where the list changed, and the stamp read where the list
    /// equals the stored one, since the stamp moves only with a write.
    pub fn set_pool_members(
        &self,
        pool_id: &str,
        members: &[MemberWrite],
        actor: &str,
    ) -> Result<i64, StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<i64> = tx
            .query_row(
                "SELECT updated_at FROM pools WHERE id = ?1",
                params![pool_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(current) = current else {
            return Err(StoreError::PoolNotFound(pool_id.to_string()));
        };
        let at = stamp_past(self.now_ms(), current);
        if !set_pool_members_in(&tx, pool_id, members, at, actor)? {
            return Ok(current);
        }
        tx.commit()?;
        Ok(at)
    }

    pub fn api_keys(&self) -> Result<Vec<ApiKeyRow>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        all_keys(&conn)
    }

    pub fn api_key(&self, id: &str) -> Result<Option<ApiKeyRow>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        conn.query_row(
            &format!("{KEY_SELECT} WHERE id = ?1"),
            params![id],
            row_to_key,
        )
        .optional()
        .map_err(StoreError::from)
    }

    /// Answers the committed row, with the `created_at` it stamped (the row's `updated_at` too) and the incarnation it
    /// took: a caller's own clock is not the generation, and a selector or a response built from the caller's row
    /// would name the wrong holder after a re-create.
    pub fn insert_api_key(&self, row: &ApiKeyRow, actor: &str) -> Result<ApiKeyRow, StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !row_exists(&tx, "pools", &row.pool_id)? {
            return Err(StoreError::PoolNotFound(row.pool_id.clone()));
        }
        // The id is reusable and the generation is this stamp, so a key created inside the millisecond its
        // previous holder was created in must not share it: the change log keeps the newest create under the
        // id through the history purge (served by `registry_changes_target`), and the stamp goes one past it
        // when the clock has not moved.
        let previous: Option<i64> = tx.query_row(
            "SELECT MAX(at) FROM registry_changes WHERE target = ?1 AND kind = 'key_created'",
            params![row.id],
            |r| r.get(0),
        )?;
        let now = self.now_ms();
        let now = previous.map_or(now, |p| stamp_past(now, p));
        let incarnation = crate::accounts::next_incarnation_in(&tx, Tombstones::ApiKey, &row.id)?;
        check_feature_accounts(&tx, row.feature_accounts.accounts())?;
        tx.execute(
            "INSERT INTO api_keys (id, label, notes, pool_id, enabled, revoked_at, expires_at, model_rules_json, model_rules_mode, long_context_twins, companion_permissions_json, body_capture_hours, secret_digest, prefix, feature_accounts_json, created_at, updated_at, rotated_at, last_used_at, retired_secret_last_used_at, incarnation) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?16, NULL, NULL, NULL, ?17)",
            params![
                row.id,
                row.label,
                row.notes,
                row.pool_id,
                row.enabled,
                row.revoked_at,
                row.expires_at,
                serde_json::to_string(&row.model_rules)?,
                row.model_rules_mode,
                row.long_context_twins,
                row.companion_permissions,
                row.body_capture_hours,
                row.secret_digest,
                row.prefix,
                row.feature_accounts,
                now,
                incarnation as i64
            ],
        )
        .map_err(|error| create_failure(&tx, "api_keys", &row.id, error.into(), StoreError::from))?;
        record_change(
            &tx,
            now,
            actor,
            "key_created",
            &row.id,
            &key_fields(row).to_string(),
        )?;
        let written = tx.query_row(
            &format!("{KEY_SELECT} WHERE id = ?1"),
            params![row.id],
            row_to_key,
        )?;
        tx.commit()?;
        Ok(written)
    }

    /// The edit fenced on the `updated_at` the caller read and on `row`'s incarnation: `Stale` when another write moved
    /// the row since, or the key was deleted and created again. Answers the `updated_at` it stamped, which a response
    /// built from `row` carries.
    #[cfg(any(test, feature = "test-support"))]
    pub fn update_api_key(
        &self,
        row: &ApiKeyRow,
        expected_updated_at: i64,
        actor: &str,
    ) -> Result<i64, StoreError> {
        self.update_api_key_with_guardrails(row, expected_updated_at, None, actor)
    }

    /// The key write with the key's own guardrail list, replaced whole in the given order when `Some`. The key's stamp
    /// moves, and so does the stamp of every guardrail whose membership in the list changed, so a guardrail save opened
    /// before the change is refused rather than restoring a detached key.
    pub fn update_api_key_with_guardrails(
        &self,
        row: &ApiKeyRow,
        expected_updated_at: i64,
        guardrails: Option<&[String]>,
        actor: &str,
    ) -> Result<i64, StoreError> {
        #[cfg(any(test, feature = "debug-hooks"))]
        self.park_on_key_write_hold();
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !row_exists(&tx, "pools", &row.pool_id)? {
            return Err(StoreError::PoolNotFound(row.pool_id.clone()));
        }
        let key_row = format!("{KEY_SELECT} WHERE id = ?1");
        let before = tx
            .query_row(&key_row, params![row.id], row_to_key)
            .optional()?
            .ok_or_else(|| StoreError::KeyNotFound(row.id.clone()))?;
        let at = stamp_past(self.now_ms(), expected_updated_at);
        let updated = tx.execute(
            "UPDATE api_keys SET label = ?2, notes = ?3, pool_id = ?4, enabled = ?5, expires_at = ?6, model_rules_json = ?7, model_rules_mode = ?8, long_context_twins = ?9, companion_permissions_json = ?10, body_capture_hours = ?11, feature_accounts_json = ?12, updated_at = ?13 WHERE id = ?1 AND updated_at = ?14 AND incarnation = ?15",
            params![
                row.id,
                row.label,
                row.notes,
                row.pool_id,
                row.enabled,
                row.expires_at,
                serde_json::to_string(&row.model_rules)?,
                row.model_rules_mode,
                row.long_context_twins,
                row.companion_permissions,
                row.body_capture_hours,
                row.feature_accounts,
                at,
                expected_updated_at,
                row.incarnation as i64
            ],
        )?;
        // The row stands, read above, so a fence that matched nothing means another write moved it.
        if updated == 0 {
            return Err(StoreError::Stale);
        }
        // Behind the fence, so a save read before an account's deletion answers stale rather than naming the id the
        // deletion cleared. A refusal here drops the transaction with the statement above.
        check_feature_accounts(&tx, row.feature_accounts.accounts())?;
        // Read back rather than taken from `row`: the edit leaves the display prefix, which the pairs name too.
        let after = tx.query_row(&key_row, params![row.id], row_to_key)?;
        let mut pairs = changed(&key_fields(&before), &key_fields(&after));
        if let Some(ids) = guardrails {
            let held = subject_guardrails(&tx, SubjectKind::Key, &row.id)?;
            with_guardrails_change(&mut pairs, &held, ids);
        }
        let diff = serde_json::Value::Object(pairs).to_string();
        record_change(&tx, at, actor, "key_updated", &row.id, &diff)?;
        if let Some(ids) = guardrails {
            set_subject_guardrails_in(&tx, &AttachmentSubject::Key(row.id.clone()), ids, at)?;
        }
        // The pool the row names, the new one on a move, so a key moving into a pool cannot run more than the bound.
        check_guardrail_bounds(&tx, &BTreeSet::from([row.pool_id.clone()]))?;
        tx.commit()?;
        Ok(at)
    }

    pub fn rotate_api_key(
        &self,
        id: &str,
        digest: &[u8],
        prefix: &str,
        at: i64,
        actor: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current: Option<(Vec<u8>, String)> = tx
            .query_row(
                "SELECT secret_digest, prefix FROM api_keys WHERE id = ?1 AND revoked_at IS NULL",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_digest, old_prefix)) = current else {
            return Err(StoreError::KeyNotFound(id.to_string()));
        };
        tx.execute(
            "DELETE FROM api_key_retired_secrets WHERE expires_at <= ?1",
            params![at],
        )?;
        // Replace, never insert beside: the grace covers the secret this rotation retires and no earlier one.
        tx.execute(
            "INSERT OR REPLACE INTO api_key_retired_secrets (key_id, secret_digest, prefix, retired_at, expires_at) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, old_digest, old_prefix, at, at + ROTATION_GRACE_MS],
        )?;
        // A new grace starts unpresented: a stamp under the retired secret this rotation just replaced would
        // otherwise read as if it belonged to the one this rotation creates.
        tx.execute(
            "UPDATE api_keys SET secret_digest = ?2, prefix = ?3, rotated_at = ?4, retired_secret_last_used_at = NULL, updated_at = MAX(?5, updated_at + 1) WHERE id = ?1",
            params![id, digest, prefix, at, self.now_ms()],
        )?;
        record_change(
            &tx,
            at,
            actor,
            "key_rotated",
            id,
            &serde_json::json!({ "prefix": prefix, "previous_secret_until": at + ROTATION_GRACE_MS }).to_string(),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn revoke_api_key(&self, id: &str, at: i64, actor: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM api_key_retired_secrets WHERE key_id = ?1",
            params![id],
        )?;
        // The stamp moves too, so an edit read before the revocation cannot write `enabled` back on.
        let updated = tx.execute(
            "UPDATE api_keys SET revoked_at = COALESCE(revoked_at, ?2), enabled = 0, \
             updated_at = MAX(?3, updated_at + 1) WHERE id = ?1",
            params![id, at, self.now_ms()],
        )?;
        if updated == 0 {
            return Err(StoreError::KeyNotFound(id.to_string()));
        }
        record_change(&tx, at, actor, "key_revoked", id, "{}")?;
        tx.commit()?;
        Ok(())
    }

    pub fn delete_api_key(&self, id: &str, actor: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        if !delete_and_bury(&tx, "api_keys", Tombstones::ApiKey, id)? {
            return Err(StoreError::KeyNotFound(id.to_string()));
        }
        tx.execute(
            "DELETE FROM guardrail_attachments WHERE subject_kind = ?1 AND subject_id = ?2",
            params![SubjectKind::Key, id],
        )?;
        tx.execute("DELETE FROM pins WHERE key_id = ?1", params![id])?;
        // Nothing reads these rows again, since a key created under the id next takes a later generation;
        // dropping them here spares the retention purge a table of dead entries.
        tx.execute("DELETE FROM session_memory WHERE key_id = ?1", params![id])?;
        // A deleted key's stored sets hold its sessions' paths, remotes and titles, and nothing reads them again.
        // With request retention off no cut would end an agent's set.
        tx.execute("DELETE FROM companion_facts WHERE key_id = ?1", params![id])?;
        let now = self.now_ms();
        record_change(&tx, now, actor, "key_deleted", id, "{}")?;
        tx.commit()?;
        Ok(())
    }

    /// `last_used_at` always; `retired_secret_last_used_at` only for a retired presentation whose `rotated_at`
    /// is still the row's.
    pub fn touch_api_key(
        &self,
        id: &str,
        at: i64,
        presented_retired: bool,
        rotated_at: Option<i64>,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        conn.execute(
            "UPDATE api_keys SET last_used_at = ?2, \
             retired_secret_last_used_at = CASE WHEN ?3 AND rotated_at IS ?4 THEN ?2 ELSE retired_secret_last_used_at END \
             WHERE id = ?1",
            params![id, at, presented_retired, rotated_at],
        )?;
        Ok(())
    }

    /// The row and its secret together: a creation that verified its key against the upstream must not leave
    /// a keyless row behind when the secret write fails.
    pub fn create_account(
        &self,
        row: &AccountRow,
        secret: Option<&Secret>,
        at: i64,
        actor: &str,
    ) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        crate::accounts::insert_account_row(&tx, row, at)
            .map_err(|error| create_failure(&tx, "accounts", &row.id, error, StoreError::from))?;
        if let Some(secret) = secret {
            store_api_key_secret(&tx, &self.key, &row.id, secret)?;
        }
        record_change(
            &tx,
            at,
            actor,
            "account_created",
            &row.id,
            &account_created_diff(row),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// A row born paired: the account with its identity, state and profile, the credential bundle at its first
    /// generation, the pairing's resolved attempt and the change record, in one transaction, so a confirm that
    /// cannot write the row leaves no credential and one that cannot write the credential leaves no row. A
    /// constraint violation on the row is `IdTaken` when a row holds `row.id`, and `IdentityTaken` when none does.
    pub fn create_paired_account(
        &self,
        row: &AccountRow,
        bundle: &NewBundle,
        profile_json: &str,
        subscription: &SubscriptionRow,
        at: i64,
        actor: &str,
    ) -> Result<u64, StoreError> {
        #[cfg(any(test, feature = "debug-hooks"))]
        self.fail_injected_commit()?;
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let incarnation = crate::accounts::insert_account_row(&tx, row, at).map_err(|error| {
            // The primary key or the identity index, and with no row under the id it is the identity's.
            create_failure(&tx, "accounts", &row.id, error, |_| {
                StoreError::IdentityTaken
            })
        })?;
        crate::accounts::write_profile_in(&tx, &row.id, profile_json, subscription, at)?;
        let generation = self
            .commit_credentials_in(
                &tx,
                &row.id,
                incarnation,
                row.lifecycle_generation,
                None,
                bundle,
                crate::credentials::CommitKind::Pairing,
                at,
            )?
            .generation;
        record_change(
            &tx,
            at,
            actor,
            "account_created",
            &row.id,
            &account_created_diff(row),
        )?;
        tx.commit()?;
        Ok(generation)
    }

    /// An edit lands whole, in one revision: every staged field or none. Discovery ran against the staged secret,
    /// and the row moving underneath (another edit, a disconnect, a deletion, a replacement under the same id) means
    /// the edit is about a row that no longer exists as it was read.
    pub fn commit_account_update(&self, u: &AccountUpdate<'_>) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let absent = || StoreError::AccountNotFound(u.id.to_string());
        let before = crate::accounts::account_in(&tx, u.id)?.ok_or_else(absent)?;
        let term = crate::accounts::subscription_term_in(&tx, u.id)?.ok_or_else(absent)?;
        let (canceled, ends_at) = u.cancellation.map(Cancellation::stored_pair).unzip();
        let (state, cause) = u.state.unzip();
        let updated = tx.execute(
            concat!(
                "UPDATE accounts SET label = ?2, ",
                state_write!("COALESCE(?3, state)", "?4", "NULL"),
                ", state_cause = COALESCE(?11, state_cause), enabled = COALESCE(?7, enabled), \
                 canceled = COALESCE(?8, canceled), \
                 subscription_ends_at = CASE WHEN ?8 IS NULL THEN subscription_ends_at ELSE ?9 END, \
                 revision = revision + 1, updated_at = ?4 \
                 WHERE id = ?1 AND incarnation = ?10 AND lifecycle_generation = ?5 AND revision = ?6"
            ),
            params![
                u.id,
                u.label,
                state,
                u.at,
                u.lifecycle_generation as i64,
                u.expected_revision as i64,
                u.enabled,
                canceled,
                ends_at.flatten(),
                u.incarnation as i64,
                cause,
            ],
        )?;
        // The row stands, read above, so a fence that matched nothing means another write moved it.
        if updated == 0 {
            return Err(StoreError::Stale);
        }
        if let Some(secret) = u.secret {
            store_api_key_secret(&tx, &self.key, u.id, secret)?;
        }
        record_change(
            &tx,
            u.at,
            u.actor,
            "account_updated",
            u.id,
            &account_pairs(&before, u, &term),
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Where a mirror starts: the newest change, read off the primary key rather than by loading a log the
    /// history purge cuts only at the retention.
    pub fn newest_registry_change_id(&self) -> Result<Option<u64>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        Ok(conn
            .query_row("SELECT MAX(id) FROM registry_changes", [], |r| {
                r.get::<_, Option<i64>>(0)
            })?
            .map(|id| id as u64))
    }

    pub fn registry_changes_after(
        &self,
        id: u64,
        limit: usize,
    ) -> Result<Vec<RegistryChange>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        let mut stmt = conn.prepare("SELECT id, at, actor, kind, target, diff_json FROM registry_changes WHERE id > ?1 ORDER BY id LIMIT ?2")?;
        let rows = stmt.query_map(params![id as i64, limit as i64], |r| {
            Ok(RegistryChange {
                id: r.get::<_, i64>(0)? as u64,
                at: r.get(1)?,
                actor: r.get(2)?,
                kind: r.get(3)?,
                target: r.get(4)?,
                diff_json: r.get(5)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(StoreError::from)
    }
}

impl Store {
    pub fn guardrails(&self) -> Result<Vec<GuardrailRow>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        all_guardrails(&conn)
    }

    pub fn guardrail(&self, id: &str) -> Result<Option<GuardrailRow>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        conn.query_row(
            &format!("{GUARDRAIL_SELECT} WHERE id = ?1"),
            params![id],
            row_to_guardrail,
        )
        .optional()
        .map_err(StoreError::from)
    }

    pub fn guardrail_attachments(&self) -> Result<Vec<GuardrailAttachment>, StoreError> {
        let conn = self.conn.lock().expect(LOCK_POISONED);
        all_guardrail_attachments(&conn)
    }

    /// The row with its attachments under one `BEGIN IMMEDIATE`, answering the committed row with its incarnation. Each
    /// pool and key it attaches to takes a stamp past its own, so a save of theirs opened before the create presents a
    /// token the row no longer carries.
    pub fn insert_guardrail(
        &self,
        row: &GuardrailRow,
        pools: &[String],
        keys: &[String],
        actor: &str,
    ) -> Result<GuardrailRow, StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = self.now_ms();
        let incarnation =
            crate::accounts::next_incarnation_in(&tx, Tombstones::Guardrail, &row.id)?;
        tx.execute(
            "INSERT INTO guardrails (id, name, description, enabled, mode, action, conditions_json, preset_id, preset_version, incarnation, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)",
            guardrail_params!(row, incarnation as i64, now),
        )
        .map_err(|error| create_failure(&tx, "guardrails", &row.id, error.into(), StoreError::from))?;
        set_guardrail_subjects_in(&tx, &row.id, SubjectKind::Pool, pools, now)?;
        set_guardrail_subjects_in(&tx, &row.id, SubjectKind::Key, keys, now)?;
        check_guardrail_bounds(&tx, &bound_pools(&tx, Some(pools), Some(keys))?)?;
        // Read back rather than taken from the caller, so the lists sit in the order the update logs them.
        record_change(
            &tx,
            now,
            actor,
            "guardrail_created",
            &row.id,
            &guardrail_fields(&tx, row)?.to_string(),
        )?;
        let written = tx.query_row(
            &format!("{GUARDRAIL_SELECT} WHERE id = ?1"),
            params![row.id],
            row_to_guardrail,
        )?;
        tx.commit()?;
        Ok(written)
    }

    /// Fenced on `expected_updated_at` and `row.incarnation`. `None` leaves that kind's attachments as they are.
    /// Answers the stamp written, which the next fenced edit reads. Each pool and key the write attaches or detaches
    /// takes a stamp past its own, so a save of theirs opened before it presents a token the row no longer carries.
    pub fn update_guardrail(
        &self,
        row: &GuardrailRow,
        expected_updated_at: i64,
        pools: Option<&[String]>,
        keys: Option<&[String]>,
        actor: &str,
    ) -> Result<i64, StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let before = tx
            .query_row(
                &format!("{GUARDRAIL_SELECT} WHERE id = ?1"),
                params![row.id],
                row_to_guardrail,
            )
            .optional()?
            .ok_or_else(|| StoreError::GuardrailNotFound(row.id.clone()))?;
        let before = guardrail_fields(&tx, &before)?;
        let at = stamp_past(self.now_ms(), expected_updated_at);
        let updated = tx.execute(
            "UPDATE guardrails SET name = ?2, description = ?3, enabled = ?4, mode = ?5, action = ?6, conditions_json = ?7, preset_id = ?8, preset_version = ?9, updated_at = ?10 WHERE id = ?1 AND updated_at = ?11 AND incarnation = ?12",
            guardrail_params!(row, at, expected_updated_at, row.incarnation as i64),
        )?;
        // The row stands, read above, so a fence that matched nothing means another write moved it.
        if updated == 0 {
            return Err(StoreError::Stale);
        }
        if let Some(pools) = pools {
            set_guardrail_subjects_in(&tx, &row.id, SubjectKind::Pool, pools, at)?;
        }
        if let Some(keys) = keys {
            set_guardrail_subjects_in(&tx, &row.id, SubjectKind::Key, keys, at)?;
        }
        check_guardrail_bounds(&tx, &bound_pools(&tx, pools, keys)?)?;
        let after = guardrail_fields(&tx, row)?;
        let diff = serde_json::Value::Object(changed(&before, &after)).to_string();
        record_change(&tx, at, actor, "guardrail_updated", &row.id, &diff)?;
        tx.commit()?;
        Ok(at)
    }

    /// The attachments go with the row through the foreign key's cascade, and the tombstone keeps the incarnation. Each
    /// pool and key it was attached to, read before the cascade, takes a stamp past its own, so a save of theirs opened
    /// before the delete presents a token the row no longer carries.
    pub fn delete_guardrail(&self, id: &str, actor: &str) -> Result<(), StoreError> {
        let mut conn = self.conn.lock().expect(LOCK_POISONED);
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = self.now_ms();
        for kind in SubjectKind::ALL {
            for subject_id in guardrail_subjects(&tx, id, kind)? {
                stamp_subject(&tx, kind.table(), &subject_id, now)?;
            }
        }
        if !delete_and_bury(&tx, "guardrails", Tombstones::Guardrail, id)? {
            return Err(StoreError::GuardrailNotFound(id.to_string()));
        }
        record_change(&tx, now, actor, "guardrail_deleted", id, "{}")?;
        tx.commit()?;
        Ok(())
    }
}

/// The subject's list replaced whole, positions 0 to n-1, every id checked against `guardrails`. The pool and key
/// dialogs show the subject's whole order, so their list is the order. Each guardrail the write attaches or detaches
/// takes a stamp past its own, so a guardrail save opened before it presents a token the row no longer carries, and a
/// reorder alone changes no guardrail's membership and stamps none.
fn set_subject_guardrails_in(
    tx: &Transaction<'_>,
    subject: &AttachmentSubject,
    ids: &[String],
    at: i64,
) -> Result<(), StoreError> {
    for id in ids {
        if !row_exists(tx, "guardrails", id)? {
            return Err(StoreError::GuardrailNotFound(id.clone()));
        }
    }
    let held = subject_guardrails(tx, subject.kind(), subject.id())?;
    tx.execute(
        "DELETE FROM guardrail_attachments WHERE subject_kind = ?1 AND subject_id = ?2",
        params![subject.kind(), subject.id()],
    )?;
    for (position, id) in ids.iter().enumerate() {
        tx.execute(
            "INSERT INTO guardrail_attachments (guardrail_id, subject_kind, subject_id, position) VALUES (?1, ?2, ?3, ?4)",
            params![id, subject.kind(), subject.id(), position as i64],
        )?;
    }
    let detached = held.iter().filter(|id| !ids.contains(id));
    let attached = ids.iter().filter(|id| !held.contains(id));
    for id in detached.chain(attached) {
        stamp_subject(tx, "guardrails", id, at)?;
    }
    Ok(())
}

/// The guardrail's subjects of one kind: a new id appended at the end of that subject's order, a held id keeping its
/// position, an id left out detached, every id checked against `pools` or `api_keys`. The guardrail dialog cannot see
/// each subject's order, so it must not reorder it. Each subject attached or detached takes a stamp past its own, so a
/// pool or key save opened before it presents a token the row no longer carries.
fn set_guardrail_subjects_in(
    tx: &Transaction<'_>,
    guardrail_id: &str,
    kind: SubjectKind,
    ids: &[String],
    at: i64,
) -> Result<(), StoreError> {
    let table = kind.table();
    for id in ids {
        if !row_exists(tx, table, id)? {
            return Err(kind.missing(id.clone()));
        }
    }
    let held = guardrail_subjects(tx, guardrail_id, kind)?;
    for subject_id in held.iter().filter(|held| !ids.contains(held)) {
        tx.execute(
            "DELETE FROM guardrail_attachments WHERE guardrail_id = ?1 AND subject_kind = ?2 AND subject_id = ?3",
            params![guardrail_id, kind, subject_id],
        )?;
        stamp_subject(tx, table, subject_id, at)?;
    }
    for subject_id in ids.iter().filter(|id| !held.contains(id)) {
        let position: i64 = tx.query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM guardrail_attachments WHERE subject_kind = ?1 AND subject_id = ?2",
            params![kind, subject_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO guardrail_attachments (guardrail_id, subject_kind, subject_id, position) VALUES (?1, ?2, ?3, ?4)",
            params![guardrail_id, kind, subject_id, position],
        )?;
        stamp_subject(tx, table, subject_id, at)?;
    }
    Ok(())
}

/// The ids a guardrail is attached to under one kind, by id, so the change log names them in one order whatever order
/// they were attached in.
fn guardrail_subjects(
    tx: &Transaction<'_>,
    guardrail_id: &str,
    kind: SubjectKind,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT subject_id FROM guardrail_attachments WHERE guardrail_id = ?1 AND subject_kind = ?2 ORDER BY subject_id",
    )?;
    let rows = stmt.query_map(params![guardrail_id, kind], |r| r.get(0))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

/// One subject's guardrails in the order it runs them.
fn subject_guardrails(
    tx: &Transaction<'_>,
    kind: SubjectKind,
    subject_id: &str,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT guardrail_id FROM guardrail_attachments WHERE subject_kind = ?1 AND subject_id = ?2 ORDER BY position",
    )?;
    let rows = stmt.query_map(params![kind, subject_id], |r| r.get(0))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

/// Each key of the pool by id with its own guardrails, off one read, so a refusal names the same first key over the
/// bound on every run.
fn pool_key_lists(
    tx: &Transaction<'_>,
    pool_id: &str,
) -> Result<Vec<(String, Vec<String>)>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT k.id, a.guardrail_id FROM api_keys k \
         LEFT JOIN guardrail_attachments a ON a.subject_kind = ?2 AND a.subject_id = k.id \
         WHERE k.pool_id = ?1 ORDER BY k.id",
    )?;
    let mut rows = stmt.query(params![pool_id, SubjectKind::Key])?;
    let mut keys: Vec<(String, Vec<String>)> = Vec::new();
    while let Some(row) = rows.next()? {
        let key_id: String = row.get(0)?;
        if keys.last().is_none_or(|(id, _)| *id != key_id) {
            keys.push((key_id, Vec::new()));
        }
        keys.last_mut()
            .expect("pushed above")
            .1
            .extend(row.get::<_, Option<String>>(1)?);
    }
    Ok(keys)
}

/// The pools a write from the guardrail's side reaches: each pool it names and the pool of each key it names.
fn bound_pools(
    tx: &Transaction<'_>,
    pools: Option<&[String]>,
    keys: Option<&[String]>,
) -> Result<BTreeSet<String>, StoreError> {
    let mut reached: BTreeSet<String> = pools.unwrap_or_default().iter().cloned().collect();
    for key_id in keys.unwrap_or_default() {
        // A key that does not exist adds no pool here, and the subject write has refused it by name.
        let pool_id: Option<String> = tx
            .query_row(
                "SELECT pool_id FROM api_keys WHERE id = ?1",
                params![key_id],
                |r| r.get(0),
            )
            .optional()?;
        reached.extend(pool_id);
    }
    Ok(reached)
}

/// The bound over the lists a write leaves, read after its subject writes and before its commit, so it counts the
/// lists the transaction commits and a stale stamp, a missing id or a refused member answers before it. A refusal
/// drops the transaction uncommitted, so it leaves nothing behind. Per pool it answers `PoolGuardrailBound` for the
/// pool's own list, then `KeyGuardrailBound` for the first key whose union is over the bound. The count runs under
/// the same lock and transaction as the rows it guards, so two writes cannot each read 63 and commit 65 together.
fn check_guardrail_bounds(
    tx: &Transaction<'_>,
    pools: &BTreeSet<String>,
) -> Result<(), StoreError> {
    for pool_id in pools {
        let pool_list = subject_guardrails(tx, SubjectKind::Pool, pool_id)?;
        let keys = pool_key_lists(tx, pool_id)?;
        let pool: std::collections::HashSet<&str> = pool_list.iter().map(String::as_str).collect();
        if pool.len() > GUARDRAIL_BOUND {
            return Err(StoreError::PoolGuardrailBound(pool_id.to_string()));
        }
        for (key_id, own) in keys {
            let union: std::collections::HashSet<&str> = own
                .iter()
                .map(String::as_str)
                .chain(pool.iter().copied())
                .collect();
            if union.len() > GUARDRAIL_BOUND {
                return Err(StoreError::KeyGuardrailBound(key_id));
            }
        }
    }
    Ok(())
}

/// A pool or key diff with the subject's list as a `from` and `to` pair, present only when the list changed, so the
/// member reads like a changed field.
fn with_guardrails_change(
    pairs: &mut serde_json::Map<String, serde_json::Value>,
    from: &[String],
    to: &[String],
) {
    if from != to {
        pairs.insert(
            "guardrails".into(),
            serde_json::json!({ "from": from, "to": to }),
        );
    }
}

/// The stored member rows of a pool in the order the write inserted them, the shape `MemberWrite` compares against.
fn stored_members(tx: &Transaction<'_>, pool_id: &str) -> Result<Vec<MemberWrite>, StoreError> {
    let mut stmt = tx.prepare(
        "SELECT account_id, priority, budget_daily_usd, budget_monthly_usd FROM pool_members WHERE pool_id = ?1 ORDER BY rowid",
    )?;
    let rows = stmt.query_map(params![pool_id], |r| {
        Ok(MemberWrite {
            account_id: r.get(0)?,
            priority: r.get(1)?,
            budget_daily_usd: r.get(2)?,
            budget_monthly_usd: r.get(3)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

/// The member half of a pool write on the caller's transaction. Writes the list where it differs from the stored
/// rows in any member, position or column, and answers whether it wrote. An equal list moves no stamp and records
/// nothing. A write checks every named account, replaces the list whole and moves the pool's `updated_at` to `at`,
/// so an edit fenced on the stamp it read before this write is refused rather than landing over it. The compare
/// reads the stored rows in `rowid` order, since they carry no position column and `rowid` keeps the request's
/// order.
fn set_pool_members_in(
    tx: &Transaction<'_>,
    pool_id: &str,
    members: &[MemberWrite],
    at: i64,
    actor: &str,
) -> Result<bool, StoreError> {
    if stored_members(tx, pool_id)? == members {
        // A moved revision is a write the stale comparison reads, so a list that changes nothing keeps the stamp.
        return Ok(false);
    }
    if tx.execute(
        "UPDATE pools SET updated_at = ?2 WHERE id = ?1",
        params![pool_id, at],
    )? == 0
    {
        return Err(StoreError::PoolNotFound(pool_id.to_string()));
    }
    for member in members {
        if !row_exists(tx, "accounts", &member.account_id)? {
            return Err(StoreError::AccountNotFound(member.account_id.clone()));
        }
    }
    // An account belongs to one pool. A member of the pool being written is fine, since the list replaces it.
    for member in members {
        let held: Option<String> = tx
            .query_row(
                "SELECT pool_id FROM pool_members WHERE account_id = ?1 AND pool_id != ?2",
                params![member.account_id, pool_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(held) = held {
            return Err(StoreError::AccountInPool {
                account_id: member.account_id.clone(),
                pool_id: held,
            });
        }
    }
    tx.execute(
        "DELETE FROM pool_members WHERE pool_id = ?1",
        params![pool_id],
    )?;
    for member in members {
        tx.execute(
            "INSERT INTO pool_members (pool_id, account_id, priority, budget_daily_usd, budget_monthly_usd) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![pool_id, member.account_id, member.priority, member.budget_daily_usd, member.budget_monthly_usd],
        )?;
    }
    let diff = serde_json::json!({ "members": members.iter().map(|m| serde_json::json!({
        "account_id": m.account_id, "priority": m.priority,
        "budget_daily_usd": m.budget_daily_usd, "budget_monthly_usd": m.budget_monthly_usd,
    })).collect::<Vec<_>>() })
    .to_string();
    record_change(tx, at, actor, "pool_members_set", pool_id, &diff)?;
    Ok(true)
}

const POOL_SELECT: &str = concat!(
    "SELECT ",
    pool_columns!(),
    ", created_at, updated_at, incarnation FROM pools"
);

/// Built from `pool_columns!` as `POOL_UPDATE` is, so a column added to the macro needs no bind numbered by hand.
static POOL_INSERT: LazyLock<String> = LazyLock::new(|| {
    let count = pool_columns!().split(',').count();
    let values = (1..=count)
        .map(|bind| format!("?{bind}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "INSERT INTO pools ({}, created_at, updated_at, incarnation) VALUES ({values}, ?{stamp}, ?{stamp}, ?{incarnation})",
        pool_columns!(),
        stamp = count + 1,
        incarnation = count + 2,
    )
});

/// Built from `pool_columns!`, so each column after `id` takes the number `pool_params!` binds it at, from `?2`.
static POOL_UPDATE: LazyLock<String> = LazyLock::new(|| {
    let count = pool_columns!().split(',').count();
    let set = pool_columns!()
        .split(',')
        .map(str::trim)
        .skip(1)
        .zip(2..)
        .map(|(column, bind)| format!("{column} = ?{bind}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "UPDATE pools SET {set}, updated_at = ?{stamp} WHERE id = ?1 AND updated_at = ?{expected} AND incarnation = ?{incarnation}",
        stamp = count + 1,
        expected = count + 2,
        incarnation = count + 3,
    )
});

const MEMBER_SELECT: &str =
    "SELECT pool_id, account_id, priority, budget_daily_usd, budget_monthly_usd FROM pool_members";
const GUARDRAIL_SELECT: &str = "SELECT id, name, description, enabled, mode, action, conditions_json, preset_id, preset_version, incarnation, created_at, updated_at FROM guardrails";
const KEY_SELECT: &str = "SELECT id, label, notes, pool_id, enabled, revoked_at, expires_at, companion_permissions_json, body_capture_hours, secret_digest, prefix, created_at, rotated_at, last_used_at, retired_secret_last_used_at, model_rules_json, model_rules_mode, long_context_twins, updated_at, incarnation, feature_accounts_json FROM api_keys";

fn all_pools(conn: &rusqlite::Connection) -> Result<Vec<PoolRow>, StoreError> {
    let mut stmt = conn.prepare(&format!("{POOL_SELECT} ORDER BY label, id"))?;
    let rows = stmt.query_map([], row_to_pool)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

pub(crate) fn all_guardrails(conn: &rusqlite::Connection) -> Result<Vec<GuardrailRow>, StoreError> {
    let mut stmt = conn.prepare(&format!("{GUARDRAIL_SELECT} ORDER BY id"))?;
    let rows = stmt.query_map([], row_to_guardrail)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

fn all_guardrail_attachments(
    conn: &rusqlite::Connection,
) -> Result<Vec<GuardrailAttachment>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT guardrail_id, subject_kind, subject_id, position FROM guardrail_attachments ORDER BY subject_kind, subject_id, position",
    )?;
    let rows = stmt.query_map([], |r| {
        let subject_id: String = r.get(2)?;
        let subject = r.get::<_, SubjectKind>(1)?.subject(subject_id);
        Ok(GuardrailAttachment {
            guardrail_id: r.get(0)?,
            subject,
            position: r.get(3)?,
        })
    })?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

fn all_members(conn: &rusqlite::Connection) -> Result<Vec<PoolMember>, StoreError> {
    let mut stmt = conn.prepare(&format!("{MEMBER_SELECT} ORDER BY pool_id, account_id"))?;
    let rows = stmt.query_map([], row_to_member)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

fn all_keys(conn: &rusqlite::Connection) -> Result<Vec<ApiKeyRow>, StoreError> {
    let mut stmt = conn.prepare(&format!("{KEY_SELECT} ORDER BY label, id"))?;
    let rows = stmt.query_map([], row_to_key)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(StoreError::from)
}

fn row_to_pool(r: &rusqlite::Row<'_>) -> rusqlite::Result<PoolRow> {
    Ok(PoolRow {
        id: r.get("id")?,
        label: r.get("label")?,
        enabled: r.get("enabled")?,
        strategy: r.get("strategy")?,
        affinity_ttl_seconds: r.get::<_, i64>("affinity_ttl_seconds")? as u64,
        overage_policy: r.get("overage_policy")?,
        five_hour_ceiling: r.get("five_hour_ceiling")?,
        weekly_ceiling: r.get("weekly_ceiling")?,
        protect_fable_allowance: r.get("protect_fable_allowance")?,
        model_rules: json_column(r, r.as_ref().column_index("model_rules_json")?)?,
        keepalive_json: r.get("keepalive_json")?,
        body_capture_hours: r.get("body_capture_hours")?,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        prefer_subscription: r.get("prefer_subscription")?,
        shedding: Shedding {
            shed_cap: r.get("shed_cap")?,
            burn_average_seconds: r.get::<_, i64>("burn_average_seconds")? as u64,
            shed_dwell_seconds: r.get::<_, i64>("shed_dwell_seconds")? as u64,
            load_shedding: r.get("load_shedding")?,
            migrate_when_spent: r.get("migrate_when_spent")?,
            warm_sessions: r.get("warm_sessions")?,
        },
        failover: Failover {
            retry_in_place_seconds: r.get::<_, i64>("retry_in_place_seconds")? as u64,
            in_flight_cap: r.get("in_flight_cap")?,
            overage_move_grace_minutes: r.get("overage_move_grace_minutes")?,
            wind_down_minutes: r.get("wind_down_minutes")?,
            return_to_plan: r.get("return_to_plan")?,
            return_to_plan_dwell_seconds: r.get("return_to_plan_dwell_seconds")?,
        },
        slow_down: SlowDown {
            slow_down: r.get("slow_down")?,
            slow_down_stretch_seconds: r.get("slow_down_stretch_seconds")?,
            slow_down_hold_seconds: r.get("slow_down_hold_seconds")?,
        },
        cache_ttl_json: r.get("cache_ttl_json")?,
        cache_diagnostics: r.get::<_, bool>("cache_diagnostics")?,
        thinking_diagnostics: r.get("thinking_diagnostics")?,
        affinity: Affinity {
            mode: r.get("affinity_mode")?,
            subagent_placement: r.get("subagent_placement")?,
            session_placement: r.get("session_placement")?,
            min_shared_prefix_tokens: r.get::<_, i64>("min_shared_prefix_tokens")? as u64,
        },
        feature_accounts: r.get("feature_accounts_json")?,
        incarnation: r.get::<_, i64>("incarnation")? as u64,
    })
}

fn row_to_member(r: &rusqlite::Row<'_>) -> rusqlite::Result<PoolMember> {
    Ok(PoolMember {
        pool_id: r.get(0)?,
        account_id: r.get(1)?,
        priority: r.get(2)?,
        budget_daily_usd: r.get(3)?,
        budget_monthly_usd: r.get(4)?,
    })
}

fn row_to_key(r: &rusqlite::Row<'_>) -> rusqlite::Result<ApiKeyRow> {
    Ok(ApiKeyRow {
        id: r.get("id")?,
        label: r.get("label")?,
        notes: r.get("notes")?,
        pool_id: r.get("pool_id")?,
        enabled: r.get("enabled")?,
        revoked_at: r.get("revoked_at")?,
        expires_at: r.get("expires_at")?,
        model_rules: json_column(r, r.as_ref().column_index("model_rules_json")?)?,
        model_rules_mode: r.get("model_rules_mode")?,
        long_context_twins: r.get("long_context_twins")?,
        companion_permissions: r.get("companion_permissions_json")?,
        body_capture_hours: r.get::<_, Option<u32>>("body_capture_hours")?,
        secret_digest: r.get("secret_digest")?,
        prefix: r.get("prefix")?,
        incarnation: r.get::<_, i64>("incarnation")? as u64,
        created_at: r.get("created_at")?,
        updated_at: r.get("updated_at")?,
        rotated_at: r.get("rotated_at")?,
        last_used_at: r.get("last_used_at")?,
        retired_secret_last_used_at: r.get("retired_secret_last_used_at")?,
        feature_accounts: r.get("feature_accounts_json")?,
    })
}

fn row_to_guardrail(r: &rusqlite::Row<'_>) -> rusqlite::Result<GuardrailRow> {
    let mode: String = r.get(4)?;
    let action: String = r.get(5)?;
    Ok(GuardrailRow {
        id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        enabled: r.get(3)?,
        mode: GuardrailMode::parse(&mode).ok_or_else(|| unknown_word(4, &mode))?,
        action: GuardrailAction::parse(&action).ok_or_else(|| unknown_word(5, &action))?,
        conditions: json_column(r, 6)?,
        preset: r
            .get::<_, Option<String>>(7)?
            .zip(r.get::<_, Option<u32>>(8)?)
            .map(|(id, version)| PresetStamp { id, version }),
        incarnation: r.get::<_, i64>(9)? as u64,
        created_at: r.get(10)?,
        updated_at: r.get(11)?,
    })
}

/// A stored word this build does not spell fails the read of its row, as a malformed rule list does, rather than
/// load a row whose meaning the build cannot know.
fn unknown_word(column: usize, word: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        crate::unknown_word_error(word),
    )
}

fn account_created_diff(row: &AccountRow) -> String {
    serde_json::json!({
        "kind": row.kind.as_str(),
        "label": row.label,
    })
    .to_string()
}

/// The pool's fields the change rows name, with each member of the stored keepalive policy under
/// `keepalive.<member>`, so a policy edit records the member it moved.
fn pool_fields(row: &PoolRow) -> serde_json::Value {
    let mut fields = serde_json::json!({
        "label": row.label,
        "enabled": row.enabled,
        "strategy": row.strategy.as_str(),
        "affinity_ttl_seconds": row.affinity_ttl_seconds,
        "overage_policy": row.overage_policy.as_str(),
        "five_hour_ceiling": row.five_hour_ceiling,
        "weekly_ceiling": row.weekly_ceiling,
        "protect_fable_allowance": row.protect_fable_allowance.as_str(),
        "model_rules": row.model_rules,
        "body_capture_hours": row.body_capture_hours,
        "prefer_subscription": row.prefer_subscription,
        "shed_cap": row.shedding.shed_cap,
        "burn_average_seconds": row.shedding.burn_average_seconds,
        "shed_dwell_seconds": row.shedding.shed_dwell_seconds,
        "load_shedding": row.shedding.load_shedding,
        "migrate_when_spent": row.shedding.migrate_when_spent,
        "warm_sessions": row.shedding.warm_sessions.as_str(),
        "slow_down": row.slow_down.slow_down,
        "slow_down_stretch_seconds": row.slow_down.slow_down_stretch_seconds,
        "slow_down_hold_seconds": row.slow_down.slow_down_hold_seconds,
        "retry_in_place_seconds": row.failover.retry_in_place_seconds,
        "in_flight_cap": row.failover.in_flight_cap,
        "overage_move_grace_minutes": row.failover.overage_move_grace_minutes,
        "wind_down_minutes": row.failover.wind_down_minutes,
        "return_to_plan": row.failover.return_to_plan.as_str(),
        "return_to_plan_dwell_seconds": row.failover.return_to_plan_dwell_seconds,
        "cache_ttl": serde_json::from_str::<serde_json::Value>(&row.cache_ttl_json).unwrap_or(serde_json::Value::Null),
        "cache_diagnostics": row.cache_diagnostics,
        "thinking_diagnostics": row.thinking_diagnostics,
        "affinity_mode": row.affinity.mode.as_str(),
        "subagent_placement": row.affinity.subagent_placement.as_str(),
        "session_placement": row.affinity.session_placement.as_str(),
        "min_shared_prefix_tokens": row.affinity.min_shared_prefix_tokens,
        "feature_accounts": Feature::ALL
            .into_iter()
            .map(|feature| {
                let account = row.feature_accounts.get(feature).as_deref();
                (feature.as_str().to_string(), account.into())
            })
            .collect::<serde_json::Map<String, serde_json::Value>>(),
    });
    if let (serde_json::Value::Object(named), Some(serde_json::Value::Object(policy))) =
        (&mut fields, parsed(&row.keepalive_json))
    {
        for (member, value) in policy {
            named.insert(format!("keepalive.{member}"), value);
        }
    }
    fields
}

fn parsed(text: &str) -> Option<serde_json::Value> {
    serde_json::from_str(text).ok()
}

/// Never the digest: the change log is read by the ledger and the UI.
fn key_fields(row: &ApiKeyRow) -> serde_json::Value {
    serde_json::json!({
        "label": row.label,
        "pool_id": row.pool_id,
        "enabled": row.enabled,
        "expires_at": row.expires_at,
        "model_rules": row.model_rules,
        "model_rules_mode": row.model_rules_mode.as_str(),
        "long_context_twins": row.long_context_twins,
        "companion_permissions": row.companion_permissions.words(),
        "body_capture_hours": row.body_capture_hours,
        "prefix": row.prefix,
        "feature_accounts": Feature::ALL
            .into_iter()
            .map(|feature| {
                let value = row.feature_accounts.get(feature);
                (
                    feature.as_str().to_string(),
                    serde_json::json!({ "mode": value.mode(), "account_id": value.account_id() }),
                )
            })
            .collect::<serde_json::Map<String, serde_json::Value>>(),
    })
}

/// The account's pairs over the five editable fields, `secret_replaced` beside them when a secret was staged. The
/// row holds the label, the state and the switch, and the term row the flag and the end.
fn account_pairs(before: &AccountRow, u: &AccountUpdate<'_>, term: &SubscriptionTerm) -> String {
    let (canceled_before, ends_at_before) = term.cancellation.stored_pair();
    let (canceled, ends_at) = u.cancellation.unwrap_or(term.cancellation).stored_pair();
    let old = serde_json::json!({
        "label": before.label,
        "enabled": before.enabled,
        "state": before.state.as_str(),
        "canceled": canceled_before,
        "subscription_ends_at": ends_at_before,
    });
    let new = serde_json::json!({
        "label": u.label,
        "enabled": u.enabled.unwrap_or(before.enabled),
        "state": u.state.map_or(before.state, |(state, _)| state).as_str(),
        "canceled": canceled,
        "subscription_ends_at": ends_at,
    });
    let mut pairs = changed(&old, &new);
    // A secret's value never reaches the log, which the ledger and the UI read.
    if u.secret.is_some() {
        pairs.insert("secret_replaced".into(), serde_json::Value::Bool(true));
    }
    serde_json::Value::Object(pairs).to_string()
}

/// Each member whose value differs between two snapshots of one row, as `{"from": old, "to": new}`: `before`'s
/// members, then the members of `after` that `before` lacks, so a save that gives a policy member the row did not
/// hold a value names it. A member one side lacks reads null there, so a null beside a missing member is no change.
fn changed(
    before: &serde_json::Value,
    after: &serde_json::Value,
) -> serde_json::Map<String, serde_json::Value> {
    let (Some(before), Some(after)) = (before.as_object(), after.as_object()) else {
        return serde_json::Map::new();
    };
    let null = &serde_json::Value::Null;
    let added = after
        .iter()
        .filter(|(field, _)| !before.contains_key(*field))
        .map(|(field, to)| (field, null, to));
    before
        .iter()
        .map(|(field, from)| (field, from, after.get(field).unwrap_or(null)))
        .chain(added)
        .filter(|(_, from, to)| from != to)
        .map(|(field, from, to)| (field.clone(), serde_json::json!({ "from": from, "to": to })))
        .collect()
}

fn guardrail_fields(
    tx: &Transaction<'_>,
    row: &GuardrailRow,
) -> Result<serde_json::Value, StoreError> {
    let pools = guardrail_subjects(tx, &row.id, SubjectKind::Pool)?;
    let keys = guardrail_subjects(tx, &row.id, SubjectKind::Key)?;
    Ok(serde_json::json!({
        "name": row.name,
        "description": row.description,
        "enabled": row.enabled,
        "mode": row.mode.as_str(),
        "action": row.action.as_str(),
        "conditions": row.conditions,
        "preset_id": row.preset.as_ref().map(|preset| &preset.id),
        "preset_version": row.preset.as_ref().map(|preset| preset.version),
        "pools": pools,
        "keys": keys,
    }))
}
