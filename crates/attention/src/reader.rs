//! The twenty-three conditions, read fresh on every call: the account states, the pools, the feature selections and the
//! stored limit resets from the registry, the refresh runs and the refresh token ends from the store, the parked
//! records, the ledger's degraded state, the unpriced models its landing or a catalog listing saw, the routing
//! conditions its hourly fold wrote and the expiries between turns its rollups count from the ledger, the routing state
//! writer's, the listeners' pairs and the feature CA from the router, the bus gaps and the caps from the keepalive
//! engine, the poll's standing from the usage service, and the exhaustions and drift refusals from the request outcomes
//! the bus arm keeps, where a pass clears an exhaustion too once the router reads a member of its pool eligible again.

use std::collections::{BTreeSet, HashMap, HashSet};

use phoebis_bus::{Event, Kind as RequestKind, Origin, Outcome, OTHER_VERSION};
use phoebis_ledger::{
    asked, polled, RoutingCondition, RoutingKind, UnpricedModel, CEILING_SETTINGS,
    FIVE_HOUR_CEILING_SETTING, SHED_CAP_SETTING, SLOW_DOWN_STRETCH_SETTING, SLOW_SETTINGS,
    WEEKLY_CEILING_SETTING,
};
use phoebis_oauth::{
    grant_states, resets_left, Grant, GrantStatus, LimitResets, PollStatus, UsageService,
};
use phoebis_routing::term::end_of;
use phoebis_routing::{feature_ready, shed_cap, Obstacle, RegistrySnapshot, DAY_MS};
use phoebis_store::{
    AccountExtras, AccountKind, AccountRow, AccountState, Feature, PoolRow, RefreshHistory,
    ResolvedAttempt, Settled, Store, StoreError,
};
use serde_json::json;

use crate::{EngineCap, EngineStanding, FeatureCaFacts, LedgerFacts, PairFacts};

/// How long after a run's first 429 the poll backoff condition holds, so a single 429 or a short run never reads 1.
pub const BACKOFF_ATTENTION_AFTER_MS: i64 = 30 * 60 * 1_000;

/// A loaded leaf holds `certificate_expiring` from this many days before its `not_after`. The router's
/// `EXPIRY_WARNING_DAYS`, which `check-config` and `status` warn under, reads this constant.
pub const CERTIFICATE_WARNING_DAYS: i64 = 30;

/// An OAuth credential holds `pairing_expiring` from this many days before its refresh token's fixed end, which no
/// refresh moves: three days leave a weekend to re-pair the account.
pub const PAIRING_WARNING_DAYS: i64 = 3;

/// An item raised `lead_days` ahead of a fixed `end`: held from the lead's start on rather than by the whole-day count
/// and dated from it, so a restart keeps the date and a dated item never starts in the future, with the whole days left
/// to `end`.
fn ahead_of(end: i64, lead_days: i64, now: i64) -> (bool, Option<i64>, i64) {
    let from = end - lead_days * DAY_MS;
    let holds = now >= from;
    (holds, holds.then_some(from), (end - now).div_euclid(DAY_MS))
}

/// How many of a holder's newest settled refresh attempts one read walks: two make the condition, and the rest date
/// the run's start as far back as the read reaches, which bounds the scan a scrape pays per account.
pub const REFRESH_RUN_READ: usize = 16;

/// The subject of the parked records served under no pool; no pool id can read `-`.
const NO_POOL: &str = "-";

/// The keepalive engine's subject, and the stem of its byte cap's subject.
const KEEPALIVE: &str = "keepalive";

/// The feature CA's subject, the key its warning line names in the router's commands too.
pub const FEATURE_CA: &str = "features.ca";

/// The most client versions the drift record holds beside the shared subject `other`. The version is the client's own
/// user agent, so without a cap a caller sending refused stamps under ever new versions would grow the record and the
/// scrape's series without bound.
const DRIFT_SUBJECTS: usize = 16;

/// Declared worst first, so the derived order is the ranking: a pool that serves nothing, a client build refused in
/// every pool, a writer that cannot persist what the router decides (a degraded ledger also holds budgeted members
/// back), a listener serving a pair whose replacement did not load (the next start would refuse the files as they
/// stand), an account that serves nothing until the operator acts, an account whose claude.ai features a selection asks
/// for and that cannot serve them, an account's credential about to lapse, an account's refresh token near its fixed
/// end, the router's own certificate about to lapse, an account's unused limit reset about to end, the fourth lapse
/// with a date on it and the one whose miss stops no traffic, priced records the ledger file keeps until the next start
/// or a replay lands them, a keepalive engine that missed bus events in the last day, windows that read stale, a model
/// that served plan-funded traffic and prices nothing, while nothing is broken, and an account whose meter charged its
/// windows off the cost model's figures. That last one names a pricing that is off and ranks above the four routing
/// conditions, whose causes it can explain. Those four stop no traffic and rank under every kind that does, worst first
/// among themselves: an account that reached its wall, a move whose destination was spent within the hour, a pool whose
/// rounds found no destination with runway, and an account whose requests waited past twice its pool's stretch
/// threshold in the day, a slow-down that worked for long. Three warnings of the keepalive engine rank last: a session
/// cap filled to 90 percent or more, then the byte cap filled as far, then cache entries that expired between turns
/// while the keepalive still held their agent, on a pool that warms caches, under a key the keepalive may probe for.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    PoolExhausted,
    ClientDrift,
    WriterDegraded,
    CertificateReloadFailed,
    ReauthRequired,
    FundingRequired,
    FeatureAccountUnavailable,
    RefreshFailed,
    PairingExpiring,
    CertificateExpiring,
    LimitResetEnding,
    LedgerRecordParked,
    KeepaliveBusGaps,
    PollBackoff,
    ModelUnpriced,
    MeterDrift,
    WallReached,
    DestinationSpent,
    ShedNoRunway,
    SlowedLong,
    SessionCap,
    KeepaliveCap,
    ExpiredBetweenTurns,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::PoolExhausted => "pool_exhausted",
            Kind::ClientDrift => "client_drift",
            Kind::WriterDegraded => "writer_degraded",
            Kind::CertificateReloadFailed => "certificate_reload_failed",
            Kind::ReauthRequired => "reauth_required",
            Kind::FundingRequired => "funding_required",
            Kind::FeatureAccountUnavailable => "feature_account_unavailable",
            Kind::RefreshFailed => "refresh_failed",
            Kind::PairingExpiring => "pairing_expiring",
            Kind::CertificateExpiring => "certificate_expiring",
            Kind::LimitResetEnding => "limit_reset_ending",
            Kind::LedgerRecordParked => "ledger_record_parked",
            Kind::KeepaliveBusGaps => "keepalive_bus_gaps",
            Kind::PollBackoff => "poll_backoff",
            Kind::ModelUnpriced => "model_unpriced",
            Kind::MeterDrift => RoutingKind::MeterDrift.as_str(),
            Kind::WallReached => RoutingKind::WallReached.as_str(),
            Kind::DestinationSpent => RoutingKind::DestinationSpent.as_str(),
            Kind::ShedNoRunway => RoutingKind::ShedNoRunway.as_str(),
            Kind::SlowedLong => RoutingKind::SlowedLong.as_str(),
            Kind::SessionCap => "session_cap",
            Kind::KeepaliveCap => "keepalive_cap",
            Kind::ExpiredBetweenTurns => "expired_between_turns",
        }
    }

    /// The ledger's kind for each of the five conditions its hourly fold writes, which pair by name. `None` for a kind
    /// the reader derives itself. Every kind is listed, so a kind added later has to say which of the two it is.
    fn routing(self) -> Option<RoutingKind> {
        match self {
            Kind::MeterDrift => Some(RoutingKind::MeterDrift),
            Kind::WallReached => Some(RoutingKind::WallReached),
            Kind::DestinationSpent => Some(RoutingKind::DestinationSpent),
            Kind::ShedNoRunway => Some(RoutingKind::ShedNoRunway),
            Kind::SlowedLong => Some(RoutingKind::SlowedLong),
            Kind::PoolExhausted
            | Kind::ClientDrift
            | Kind::WriterDegraded
            | Kind::CertificateReloadFailed
            | Kind::ReauthRequired
            | Kind::FundingRequired
            | Kind::FeatureAccountUnavailable
            | Kind::RefreshFailed
            | Kind::PairingExpiring
            | Kind::CertificateExpiring
            | Kind::LimitResetEnding
            | Kind::LedgerRecordParked
            | Kind::KeepaliveBusGaps
            | Kind::PollBackoff
            | Kind::ModelUnpriced
            | Kind::SessionCap
            | Kind::KeepaliveCap
            | Kind::ExpiredBetweenTurns => None,
        }
    }
}

phoebis_store::text_enum! {
    plain
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum SubjectKind {
        Account => "account",
        Client => "client",
        Pool => "pool",
        /// One of the process's own components: the ledger or the routing state writer, a listener's pair by its key
        /// (`proxy.tls`, `admin.tls`), the feature CA as `features.ca`, the keepalive engine (`keepalive`, and
        /// `keepalive.retained` for its byte cap), a session cap by its config key (`sessions.max_sessions`,
        /// `sessions.max_agents`), or `-` for a parked record served under no pool.
        Router => "router",
        /// A model by its undated id.
        Model => "model",
    }
}

/// What a condition is about: the account's or the pool's id and label, the client version as both, the router's own
/// component as both, or a model's undated id as both. The cache warming's subjects and the session engine's two are
/// the exception among the router's components: the first share the label `Keepalive`, and the second share the label
/// `Sessions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subject {
    pub kind: SubjectKind,
    pub id: String,
    pub label: String,
}

impl Subject {
    fn new(kind: SubjectKind, id: String, label: String) -> Subject {
        Subject { kind, id, label }
    }

    fn account(account: &AccountRow) -> Subject {
        Subject {
            kind: SubjectKind::Account,
            id: account.id.clone(),
            label: account.label.clone(),
        }
    }

    fn client(version: &str) -> Subject {
        Subject {
            kind: SubjectKind::Client,
            id: version.into(),
            label: version.into(),
        }
    }

    fn pool(pool: &PoolRow) -> Subject {
        Subject {
            kind: SubjectKind::Pool,
            id: pool.id.clone(),
            label: pool.label.clone(),
        }
    }

    fn router(component: &str) -> Subject {
        Subject {
            kind: SubjectKind::Router,
            id: component.into(),
            label: component.into(),
        }
    }

    fn keepalive(id: &str) -> Subject {
        Subject {
            kind: SubjectKind::Router,
            id: id.into(),
            label: "Keepalive".into(),
        }
    }

    fn model(model: &str) -> Subject {
        Subject {
            kind: SubjectKind::Model,
            id: model.into(),
            label: model.into(),
        }
    }
}

/// The console page where the operator fixes the condition, and the row it opens there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub page: &'static str,
    pub id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Condition {
    pub kind: Kind,
    pub subject: Subject,
    pub holds: bool,
    /// When the condition started, in Unix milliseconds. `None` while it does not hold.
    pub since: Option<i64>,
    /// The pools the condition belongs to, so a pool card filters the same list the dashboard reads.
    pub pools: Vec<String>,
    /// `None` for a drift refusal that carried no key, a router subject, and a pool deleted under a parked record,
    /// which leave nothing to open, and for an unpriced model, whose cost reference dialog opens from a link on a
    /// tab and has no address of its own.
    pub link: Option<Link>,
    pub detail: serde_json::Value,
}

/// The request-fed state and the first-seen times of the conditions `dated_condition` dates, a degraded writer and
/// the keepalive engine's four. Nothing of it is stored: a restart starts every exhaustion and refusal over, and
/// those conditions date themselves from the first read that sees them.
#[derive(Default)]
pub(crate) struct ReaderState {
    drift: HashMap<String, Drift>,
    exhausted: HashMap<String, Exhausted>,
    state_since: HashMap<(Kind, String), i64>,
}

struct Exhausted {
    key: Option<String>,
    since: i64,
}

/// Each held pool with its entry's `since`, which a read hands back for the pools that serve again, so the pass clears
/// an entry only while it still carries that `since`.
pub(crate) fn held_pools(state: &ReaderState) -> Vec<(String, i64)> {
    state
        .exhausted
        .iter()
        .map(|(pool, held)| (pool.clone(), held.since))
        .collect()
}

/// One client version refused for drift since the process started. A cleared version keeps its record, so its series
/// reads 0 under the same labels instead of vanishing, until a newer version needs its place.
struct Drift {
    active: bool,
    /// The key of the newest refused request, which the link opens.
    key: Option<String>,
    since: i64,
    trigger: String,
}

/// The bus arm's reading of one event: an exhausted outcome on a pool enters it and a succeeded one clears it, as does
/// a read that finds a member of the pool eligible. A drift refusal activates the subject of its version, or `other`
/// where the cap leaves no place for that subject, and a relayed client inference clears the subject of its own
/// version, so a release version's inference clears that version's item and never `other`.
pub(crate) fn observe(state: &mut ReaderState, event: &Event) {
    match event {
        Event::RequestComplete(c) => {
            if let Some(pool) = &c.pool_id {
                match c.outcome {
                    Outcome::Exhausted => {
                        state
                            .exhausted
                            .entry(pool.clone())
                            .or_insert_with(|| Exhausted {
                                key: c.key_id.clone(),
                                since: c.finished_at,
                            });
                    }
                    Outcome::Succeeded => {
                        state.exhausted.remove(pool);
                    }
                    _ => {}
                }
            }
            // A completion that names no version is filed under one name on both paths, so a refusal without a
            // version clears on a relayed client inference without one.
            let version = phoebis_bus::version_subject(c.client_version.as_deref());
            if let Some(trigger) = &c.client_drift {
                // `other` takes no room of the sixteen, so a version that files under it evicts nothing.
                let versions = state
                    .drift
                    .keys()
                    .filter(|held| held.as_str() != OTHER_VERSION)
                    .count();
                let subject = if version == OTHER_VERSION
                    || state.drift.contains_key(version)
                    || versions < DRIFT_SUBJECTS
                    || evict_drift(&mut state.drift)
                {
                    version
                } else {
                    OTHER_VERSION
                };
                let drift = state.drift.entry(subject.into()).or_insert_with(|| Drift {
                    active: false,
                    key: None,
                    since: c.finished_at,
                    trigger: trigger.clone(),
                });
                if !drift.active {
                    drift.active = true;
                    drift.since = c.finished_at;
                }
                drift.key.clone_from(&c.key_id);
                drift.trigger.clone_from(trigger);
            } else if c.outcome == Outcome::Succeeded
                && c.origin == Origin::Client
                && c.kind == RequestKind::Inference
            {
                // Only a relayed client inference says the build passes the stamp check again: a count carries no
                // stamped line, a keepalive request replays a body the router kept rather than the client's next one,
                // and a request refused for any other reason says nothing about its version.
                if let Some(drift) = state.drift.get_mut(version) {
                    drift.active = false;
                }
            }
        }
        Event::AccountSelected(_)
        | Event::FeatureCall(_)
        | Event::RequestObserved(_)
        | Event::ResponseChunk(_)
        | Event::ResponseHead(_) => {}
    }
}

/// Makes room for a new version at the cap: the cleared version whose run started first goes, and the answer says
/// whether one went. Where none did, the new version files under the shared subject, so the cap takes no holding
/// version off the list.
fn evict_drift(drift: &mut HashMap<String, Drift>) -> bool {
    let oldest = drift
        .iter()
        .filter(|&(version, d)| !d.active && version != OTHER_VERSION)
        .min_by_key(|&(version, d)| (d.since, version))
        .map(|(version, _)| version.clone());
    let Some(version) = oldest else {
        return false;
    };
    drift.remove(&version);
    true
}

/// A condition about a pool, one of the router's own components or a model. `card` names the pool whose card the
/// condition joins and opens: a live pool's own, and `None` for a pool the registry no longer holds and for every
/// other subject.
fn condition_for(
    kind: Kind,
    subject: Subject,
    card: Option<&str>,
    holds: bool,
    since: Option<i64>,
    detail: serde_json::Value,
) -> Condition {
    Condition {
        kind,
        subject,
        holds,
        since,
        pools: card.iter().map(|id| id.to_string()).collect(),
        link: card.map(|id| Link {
            page: "pools",
            id: id.to_string(),
        }),
        detail,
    }
}

/// The `certificate_expiring` condition of the router's certificate under `key`, read from `cert_file`, which ends at
/// `not_after_ms`.
fn certificate_expiring(key: &str, cert_file: &str, not_after_ms: i64, now: i64) -> Condition {
    let (expiring, since, days_left) = ahead_of(not_after_ms, CERTIFICATE_WARNING_DAYS, now);
    condition_for(
        Kind::CertificateExpiring,
        Subject::router(key),
        None,
        expiring,
        since,
        json!({ "cert_file": cert_file, "days_left": days_left, "expires": not_after_ms }),
    )
}

/// A condition about an account, which joins its pools' cards and opens the account while the registry holds it
/// (`live`): one whose account the registry no longer holds belongs to no card and opens nothing.
fn account_condition(
    kind: Kind,
    subject: Subject,
    pools: &[String],
    live: bool,
    holds: bool,
    since: Option<i64>,
    detail: serde_json::Value,
) -> Condition {
    let link = live.then(|| Link {
        page: "accounts",
        id: subject.id.clone(),
    });
    Condition {
        kind,
        subject,
        holds,
        since,
        pools: if live { pools.to_vec() } else { Vec::new() },
        link,
        detail,
    }
}

/// A condition about a subject that joins no card and whose source records no start time, dated under the subject's
/// own id by the first read that saw it hold. The entry joins `seen`, so the prune at the end of the read keeps it for
/// as long as the state holds.
fn dated_condition(
    state: &mut ReaderState,
    seen: &mut HashSet<(Kind, String)>,
    kind: Kind,
    subject: Subject,
    holds: bool,
    now: i64,
    detail: serde_json::Value,
) -> Condition {
    let since = holds.then(|| {
        let entry = (kind, subject.id.clone());
        seen.insert(entry.clone());
        *state.state_since.entry(entry).or_insert(now)
    });
    condition_for(kind, subject, None, holds, since, detail)
}

/// A cap's condition, held from 90 percent of its max. The session engine's caps and the byte cap read through this one
/// function, so the two kinds keep one threshold and one detail.
fn cap_condition(
    state: &mut ReaderState,
    seen: &mut HashSet<(Kind, String)>,
    kind: Kind,
    subject: Subject,
    cap: &EngineCap,
    now: i64,
) -> Condition {
    let full = cap.max > 0 && cap.count * 100 >= cap.max * 90;
    // NaN has no JSON number, so a max of 0 reads 0.
    let pct = if cap.max == 0 {
        0.0
    } else {
        cap.count as f64 / cap.max as f64
    };
    dated_condition(
        state,
        seen,
        kind,
        subject,
        full,
        now,
        json!({ "cap": cap.name, "count": cap.count, "max": cap.max, "pct": pct }),
    )
}

/// Each live subject as `(id, label, true)`, then each id the rows name that none of them has, labeled by its id and
/// marked gone, so a deleted subject keeps its condition until its row goes.
fn with_orphans<'a>(
    live: impl IntoIterator<Item = (String, String)>,
    named: impl IntoIterator<Item = &'a str>,
) -> Vec<(String, String, bool)> {
    let mut subjects: Vec<(String, String, bool)> = live
        .into_iter()
        .map(|(id, label)| (id, label, true))
        .collect();
    for id in named {
        if !subjects.iter().any(|(known, _, _)| known == id) {
            subjects.push((id.to_string(), id.to_string(), false));
        }
    }
    subjects
}

/// Each account's pools, from one walk of the snapshot's memberships. An account no pool holds has no entry.
fn account_pools(snapshot: &RegistrySnapshot) -> HashMap<String, Vec<String>> {
    let mut pools: HashMap<String, Vec<String>> = HashMap::new();
    for pool in snapshot.pools() {
        for member in snapshot.members(&pool.id).iter() {
            pools
                .entry(member.account_id.clone())
                .or_default()
                .push(pool.id.clone());
        }
    }
    pools
}

/// One feature selection that names an account: a pool's own, or a key's own with the key's pool.
struct Selection {
    feature: Feature,
    key: Option<String>,
    pool: String,
}

/// Each account's selections, from one walk of the snapshot's pools and keys, in the order the detail lists them.
/// A key that inherits its pool's account is no selection of its own. A revoked key's selection is left out, and a
/// disabled or an expired key's counts, since one edit makes such a key serve.
fn feature_selections(snapshot: &RegistrySnapshot) -> HashMap<String, Vec<Selection>> {
    let mut selections: HashMap<String, Vec<Selection>> = HashMap::new();
    let mut select = |account: &str, selection: Selection| {
        selections
            .entry(account.to_string())
            .or_default()
            .push(selection);
    };
    for pool in snapshot.pools() {
        for feature in Feature::ALL {
            if let Some(account) = pool.feature_accounts.get(feature) {
                select(
                    account,
                    Selection {
                        feature,
                        key: None,
                        pool: pool.id.clone(),
                    },
                );
            }
        }
    }
    for key in snapshot.keys() {
        // A revoked key sends no call again and no edit turns it back, so its selection can meet no refusal.
        if key.revoked_at.is_some() {
            continue;
        }
        for feature in Feature::ALL {
            if let Some(account) = key.feature_accounts.get(feature).account_id() {
                select(
                    account,
                    Selection {
                        feature,
                        key: Some(key.id.clone()),
                        pool: key.pool_id.clone(),
                    },
                );
            }
        }
    }
    // A pool's own selection has no key, and `None` orders first, so it stands ahead of its keys'.
    for list in selections.values_mut() {
        list.sort_by(|a, b| (&a.pool, &a.key, a.feature).cmp(&(&b.pool, &b.key, b.feature)));
    }
    selections
}

/// Each OAuth account's newest settled refresh attempts and its refresh token end as its stored credential holds it,
/// both read from the store at each read rather than kept here: a run of failures survives a restart, and the later
/// end a re-pair stores clears the item at the next read.
pub(crate) fn refresh_facts(
    store: &Store,
    accounts: &[(AccountRow, AccountExtras)],
) -> Result<HashMap<String, RefreshHistory>, StoreError> {
    let holders: Vec<(&str, u64)> = accounts
        .iter()
        .filter(|(account, _)| account.kind == AccountKind::Oauth)
        .map(|(account, _)| (account.id.as_str(), account.incarnation))
        .collect();
    store.refresh_histories(&holders, REFRESH_RUN_READ)
}

/// What the reset condition reads beside the accounts and their extras: the warning's days.
pub(crate) struct ResetFacts {
    pub warning_days: u32,
}

/// Each asked account's stored block, parsed once per read for the reset-ending item and the wall's join both.
pub(crate) fn blocks(accounts: &[(AccountRow, AccountExtras)]) -> HashMap<&str, LimitResets> {
    accounts
        .iter()
        .filter_map(|(account, extras)| {
            let block = asked(account, extras)
                .then(|| LimitResets::stored(extras))
                .flatten()?;
            Some((account.id.as_str(), block))
        })
        .collect()
}

/// The usage service's reads of one pass by account id: each polled account's poll status, and the wall's `reset` of
/// each account that a `wall_reached` row of `rows` names, joined from its block in `blocks` and the windows the
/// service reads at their limit for it. An account the service answers nothing for has no entry, and neither has one
/// whose wall offers no reset.
pub(crate) fn usage_reads<'a>(
    usage: &UsageService,
    accounts: &'a [(AccountRow, AccountExtras)],
    blocks: &HashMap<&str, LimitResets>,
    rows: &[RoutingCondition],
    now: i64,
) -> (
    HashMap<&'a str, PollStatus>,
    HashMap<&'a str, serde_json::Value>,
) {
    let polls = accounts
        .iter()
        .filter(|(account, _)| polled(account.kind, account.state))
        .filter_map(|(account, _)| Some((account.id.as_str(), usage.poll_status(&account.id)?)))
        .collect();
    let walled: HashSet<&str> = rows
        .iter()
        .filter(|row| row.kind == RoutingKind::WallReached)
        .map(|row| row.subject_id.as_str())
        .collect();
    let wall_resets = accounts
        .iter()
        .filter(|(account, _)| walled.contains(account.id.as_str()))
        .filter_map(|(account, _)| {
            let id = account.id.as_str();
            let reset = wall_reset(blocks.get(id)?, &usage.windows_at_limit_for(account)?, now)?;
            Some((id, reset))
        })
        .collect();
    (polls, wall_resets)
}

/// The inputs of one pass of `conditions`.
pub(crate) struct Reads<'a> {
    /// The registry's accounts, each with its extras, whose stored limit resets `limit_reset_ending` and the wall's
    /// `reset` read and whose state instants date the two account states and the `feature_account_unavailable` of an
    /// account that is not ready.
    pub accounts: &'a [(AccountRow, AccountExtras)],
    /// The stored limit resets of `accounts`, parsed.
    pub blocks: &'a HashMap<&'a str, LimitResets>,
    /// `None` on a router without the feature listener, and `features.ca` then has no series.
    pub feature_ca: Option<&'a FeatureCaFacts>,
    pub keepalive: &'a EngineStanding,
    /// The parked rows, the fold's routing conditions and, by pool and key, the expiries between turns of the 24 whole
    /// hours before the current hour and the current hour so far. `None` where no ledger is built, and none of
    /// `ledger_record_parked`, `meter_drift`, the four routing conditions (`wall_reached`, `destination_spent`,
    /// `shed_no_runway` and `slowed_long`) and `expired_between_turns` then has a series.
    pub ledger: Option<&'a LedgerFacts>,
    pub ledger_degraded: bool,
    /// `None` where no listener is built, and neither certificate kind then has a series.
    pub pairs: Option<&'a [PairFacts]>,
    /// The usage service's poll status by account id, empty where no usage service is built.
    pub polls: &'a HashMap<&'a str, PollStatus>,
    pub refresh_facts: &'a HashMap<String, RefreshHistory>,
    pub resets: &'a ResetFacts,
    pub routing_degraded: bool,
    /// Each held pool in which the router read a member eligible, with the `since` that its entry carried. The pass
    /// clears each whose entry still carries it.
    pub serving: &'a [(String, i64)],
    pub snapshot: &'a RegistrySnapshot,
    /// The ledger's unpriced models, empty where no ledger is built.
    pub unpriced: &'a [UnpricedModel],
    /// The wall's `reset` by account id, empty where no usage service is built.
    pub wall_resets: &'a HashMap<&'a str, serde_json::Value>,
}

/// Every condition the router can tell about now: a series for every subject the kind applies to, holding or clear, so
/// a cleared condition reads 0 on the scrape rather than vanishing. The metrics listener and the admin route read this
/// one function, so a scrape and the dashboard never disagree. The caller makes each read that can wait or fail before
/// it takes the reader's state, and a read that fails fails the whole answer, since a series answered without its
/// evidence could clear a real alarm. Where a ledger is built, `destination_spent` stops holding once a
/// `window_cleared` followed its spent window. `pairing_expiring` has a series for an OAuth account whose credential
/// holds a refresh token end and for no other account. `feature_account_unavailable` has a series for each OAuth
/// account, since a selection names no other.
pub(crate) fn conditions(state: &mut ReaderState, reads: &Reads<'_>, now: i64) -> Vec<Condition> {
    let Reads {
        accounts,
        blocks,
        feature_ca,
        keepalive,
        ledger,
        ledger_degraded,
        pairs,
        polls,
        refresh_facts,
        resets,
        routing_degraded,
        serving,
        snapshot,
        unpriced,
        wall_resets,
    } = *reads;
    let pools_of = account_pools(snapshot);
    let selections_of = feature_selections(snapshot);
    let mut out = Vec::new();
    // A deleted pool's exhaustion goes with it, so a pool created later under the same id starts clear.
    state.exhausted.retain(|id, _| snapshot.pool(id).is_some());
    // An entry that a success removed and an exhaustion raised again after the router's read carries another `since`
    // and stands. A second exhaustion keeps its entry's `since` and leaves with it, and the pool's next exhausted
    // request raises the item again.
    for (pool, since) in serving {
        if state
            .exhausted
            .get(pool)
            .is_some_and(|held| held.since == *since)
        {
            state.exhausted.remove(pool);
        }
    }
    for pool in snapshot.pools() {
        let held = state.exhausted.get(&pool.id);
        out.push(condition_for(
            Kind::PoolExhausted,
            Subject::pool(pool),
            Some(&pool.id),
            held.is_some(),
            held.map(|e| e.since),
            json!({ "key": held.and_then(|e| e.key.clone()), "pool": pool.id }),
        ));
    }
    let mut seen = HashSet::new();
    // The two writers are the process's own components and a subject of their own, so the dashboard never reads a
    // stalled disk as an exhausted pool. Neither records when it degraded, so the first read that sees it dates it.
    for (component, degraded) in [("ledger", ledger_degraded), ("routing", routing_degraded)] {
        out.push(dated_condition(
            state,
            &mut seen,
            Kind::WriterDegraded,
            Subject::router(component),
            degraded,
            now,
            json!({ "component": component }),
        ));
    }
    // The pairs the router serves rather than the files on disk: a pair replaced and not yet reloaded changes neither
    // condition, and the operator who reads the files has `status` and `check-config`.
    for pair in pairs.unwrap_or_default() {
        let cert_file = pair.cert_file.display().to_string();
        out.push(condition_for(
            Kind::CertificateReloadFailed,
            Subject::router(&pair.key),
            None,
            pair.failed.is_some(),
            pair.failed.as_ref().map(|(at, _)| *at),
            json!({
                "cert_file": cert_file,
                "error": pair.failed.as_ref().map(|(_, line)| line),
                "key_file": pair.key_file.display().to_string(),
                "serving_since": pair.loaded_at,
            }),
        ));
        // Judged on this read's clock rather than at the load, so a pair loaded with time to spare raises the
        // condition when its day comes without a reload.
        out.push(certificate_expiring(
            &pair.key,
            &cert_file,
            pair.not_after_ms,
            now,
        ));
    }
    // Nothing reloads the CA, so it raises the end's kind alone, judged on this read's clock as a pair's is.
    if let Some(ca) = feature_ca {
        out.push(certificate_expiring(
            FEATURE_CA,
            &ca.cert_file.display().to_string(),
            ca.not_after_ms,
            now,
        ));
    }
    if let Some(parked) = ledger.map(|l| l.parked.as_slice()) {
        // The snapshot's pools, then the pools the parked rows name that the snapshot no longer holds: a pool deleted
        // under a parked record keeps the condition, labeled by its id and opening nothing, until the next start or
        // a replay lands the row.
        let pools = with_orphans(
            snapshot
                .pools()
                .map(|pool| (pool.id.clone(), pool.label.clone())),
            parked.iter().filter_map(|p| p.pool_id.as_deref()),
        );
        for (pool_id, label, live) in pools {
            let row = parked
                .iter()
                .find(|p| p.pool_id.as_deref() == Some(pool_id.as_str()));
            out.push(condition_for(
                Kind::LedgerRecordParked,
                Subject::new(SubjectKind::Pool, pool_id.clone(), label),
                live.then_some(pool_id.as_str()),
                row.is_some(),
                row.map(|r| r.oldest_at),
                json!({
                    "accounts": row.map(|r| r.account_ids.clone()).unwrap_or_default(),
                    "count": row.map_or(0, |r| r.count),
                    "pool": pool_id,
                }),
            ));
        }
        if let Some(row) = parked.iter().find(|p| p.pool_id.is_none()) {
            out.push(condition_for(
                Kind::LedgerRecordParked,
                Subject::router(NO_POOL),
                None,
                true,
                Some(row.oldest_at),
                json!({ "accounts": row.account_ids, "count": row.count, "pool": null }),
            ));
        }
    }
    for (version, drift) in &state.drift {
        let pool = drift
            .key
            .as_deref()
            .and_then(|key| snapshot.key(key))
            .map(|k| k.pool_id.clone());
        out.push(Condition {
            kind: Kind::ClientDrift,
            subject: Subject::client(version),
            holds: drift.active,
            since: drift.active.then_some(drift.since),
            pools: pool.into_iter().collect(),
            link: drift.key.as_ref().map(|key| Link {
                page: "keys",
                id: key.clone(),
            }),
            detail: json!({ "client_version": version, "key": drift.key, "trigger": drift.trigger }),
        });
    }
    for (account, extras) in accounts {
        let pools = pools_of
            .get(&account.id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let condition = |kind: Kind, holds: bool, since: Option<i64>, detail: serde_json::Value| {
            account_condition(
                kind,
                Subject::account(account),
                pools,
                true,
                holds,
                since,
                detail,
            )
        };
        // Every account carries the re-auth series, since the relay marks an API key the upstream refuses the
        // same way as an OAuth login, and only an API key runs out of funding.
        let mut states = vec![(Kind::ReauthRequired, AccountState::ReauthRequired)];
        if account.kind == AccountKind::ApiKey {
            states.push((Kind::FundingRequired, AccountState::FundingRequired));
        }
        for (kind, held_state) in states {
            let holds = account.state == held_state;
            let since = holds.then_some(extras.state_changed_at);
            out.push(condition(
                kind,
                holds,
                since,
                json!({ "account": account.id, "label": account.label }),
            ));
        }
        if account.kind == AccountKind::Oauth {
            let selections = selections_of
                .get(&account.id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            // The listener's own test, so the item holds while the account refuses the calls its selections send.
            // A deletion clears each selection that names the account, so `Deleted` never holds the item.
            let (obstacle, since) = match feature_ready(snapshot, &account.id, now) {
                Err(Obstacle::Unready) => (Some("unready"), Some(extras.state_changed_at)),
                // The least of the term's ends, which is no later than the read wherever the term has ended, so a
                // later end that still stands dates nothing.
                Err(Obstacle::Ended) => (
                    Some("ended"),
                    snapshot
                        .term(&account.id)
                        .and_then(|term| end_of(term, now)),
                ),
                _ => (None, None),
            };
            let holds = obstacle.is_some() && !selections.is_empty();
            // The selecting pools, a member's pools or not, each once: the selections stand in the order of the pools.
            let mut cards: Vec<String> = selections.iter().map(|s| s.pool.clone()).collect();
            cards.dedup();
            out.push(account_condition(
                Kind::FeatureAccountUnavailable,
                Subject::account(account),
                &cards,
                true,
                holds,
                since.filter(|_| holds),
                json!({
                    "account": account.id,
                    "label": account.label,
                    "obstacle": obstacle,
                    "selections": selections
                        .iter()
                        .map(|s| json!({ "feature": s.feature.as_str(), "key": s.key, "pool": s.pool }))
                        .collect::<Vec<_>>(),
                }),
            ));
            let refresh = refresh_facts.get(&account.id);
            let attempts = refresh
                .map(|facts| facts.attempts.as_slice())
                .unwrap_or_default();
            // A commit ends the run, and so does a `superseded` settlement, which exists only because a newer bundle
            // committed.
            let run: Vec<&ResolvedAttempt> = attempts
                .iter()
                .take_while(|a| {
                    !matches!(
                        a.settled(),
                        Settled::Committed | Settled::Paired | Settled::Superseded
                    )
                })
                .collect();
            // One failure is a token endpoint having a bad moment; two in a row is a credential that is not coming
            // back on its own.
            let holds = run.len() >= 2;
            let newest = run.first();
            out.push(condition(
                Kind::RefreshFailed,
                holds,
                holds.then(|| run.last().map(|a| a.started_at)).flatten(),
                json!({
                    "account": account.id,
                    "failures": run.len(),
                    "last_error": newest.and_then(|a| a.detail.clone()),
                    "outcome": newest.map(|a| a.outcome.as_str()),
                }),
            ));
            // The refresh token ends at a fixed instant no refresh moves, so the item rises ahead of the failed
            // refresh that would otherwise be its first sign. Held past the end until a re-pair stores an end more
            // than 3 days away, or the account is disconnected or deleted.
            if let Some(expires) = refresh.and_then(|facts| facts.refresh_expires_at) {
                let (expiring, since, days_left) = ahead_of(expires, PAIRING_WARNING_DAYS, now);
                out.push(condition(
                    Kind::PairingExpiring,
                    expiring,
                    since,
                    json!({
                        "account": account.id,
                        "label": account.label,
                        "days_left": days_left,
                        "expires": expires,
                    }),
                ));
            }
        }
        if polled(account.kind, account.state) {
            // A series from before the account's first poll status exists, as after a restart, reading 0.
            let status = polls.get(account.id.as_str());
            let backoff_since = status.and_then(|s| s.backoff_since);
            let holds =
                backoff_since.is_some_and(|since| since <= now - BACKOFF_ATTENTION_AFTER_MS);
            out.push(condition(
                Kind::PollBackoff,
                holds,
                backoff_since.filter(|_| holds),
                json!({
                    "account": account.id,
                    "backoff_since": backoff_since,
                    "next_attempt_at": status.and_then(|s| s.next_attempt_at),
                    "rate_limited_in_a_row": status.map(|s| s.rate_limited_in_a_row),
                }),
            ));
            if asked(account, extras) {
                let (since, detail) = reset_ending(
                    &account.id,
                    blocks.get(account.id.as_str()),
                    resets.warning_days,
                    now,
                );
                out.push(condition(
                    Kind::LimitResetEnding,
                    since.is_some(),
                    since,
                    detail,
                ));
            }
        }
    }
    // A model belongs to no pool card. A model a revision weighted keeps its entry, so its series reads 0.
    for entry in unpriced {
        out.push(condition_for(
            Kind::ModelUnpriced,
            Subject::model(&entry.model),
            None,
            entry.since.is_some(),
            entry.since,
            json!({
                "model": entry.model,
                "requests": entry.requests,
            }),
        ));
    }
    if let Some(rows) = ledger.map(|l| l.routing.as_slice()) {
        out.extend(routing_conditions(
            snapshot,
            &pools_of,
            accounts,
            rows,
            wall_resets,
        ));
    }
    // `bus_gaps` counts since the start, so the item reads the last gap's instant: on the counter alone it would
    // stand until a restart.
    let gapped = keepalive
        .last_bus_gap_at
        .is_some_and(|at| now - at < DAY_MS);
    out.push(dated_condition(
        state,
        &mut seen,
        Kind::KeepaliveBusGaps,
        Subject::keepalive(KEEPALIVE),
        gapped,
        now,
        json!({ "gaps": keepalive.bus_gaps, "last_at": keepalive.last_bus_gap_at }),
    ));
    for cap in &keepalive.session_caps {
        let subject = Subject::new(
            SubjectKind::Router,
            format!("sessions.max_{}", cap.name),
            "Sessions".into(),
        );
        out.push(cap_condition(
            state,
            &mut seen,
            Kind::SessionCap,
            subject,
            cap,
            now,
        ));
    }
    let retained = &keepalive.retained;
    out.push(cap_condition(
        state,
        &mut seen,
        Kind::KeepaliveCap,
        Subject::keepalive(&format!("{KEEPALIVE}.{}", retained.name)),
        retained,
        now,
    ));
    if let Some(expired) = ledger.map(|l| l.expired.as_slice()) {
        // An expiry counts where probing could have prevented it: on a pool that warms caches, under a key the
        // keepalive may probe for. The policy and the permission are read now, so an expiry from before a switch
        // counts for up to 25 hours.
        let expired: u64 = expired
            .iter()
            .filter(|row| keepalive.warming.contains(&row.pool_id))
            .filter(|row| {
                snapshot
                    .key(&row.key_id)
                    .is_some_and(|key| key.companion_permissions.keepalive)
            })
            .map(|row| row.expired)
            .sum();
        let holds = expired > 0;
        out.push(dated_condition(
            state,
            &mut seen,
            Kind::ExpiredBetweenTurns,
            Subject::keepalive(KEEPALIVE),
            holds,
            now,
            json!({ "expired": expired }),
        ));
    }
    // A cleared condition and one whose subject this read no longer lists lose their first-seen time, so the next
    // holding read dates it afresh.
    state.state_since.retain(|entry, _| seen.contains(entry));
    out
}

/// Since when an unused reset of the block ends within the warning's days, `None` while none does, and the item's
/// detail, which is about the grant that ends first.
fn reset_ending(
    account_id: &str,
    block: Option<&LimitResets>,
    warning_days: u32,
    now: i64,
) -> (Option<i64>, serde_json::Value) {
    let threshold = i64::from(warning_days) * DAY_MS;
    let ending: Vec<&Grant> = block
        .into_iter()
        .flat_map(|block| &block.grants)
        .filter(|g| g.resets_left > 0 && g.ends_at > now && g.ends_at <= now + threshold)
        .collect();
    // `min_by_key` answers the first of several that end together, which is the block's order.
    let first = ending.iter().min_by_key(|g| g.ends_at);
    let detail = json!({
        "account": account_id,
        "clears": first.map(|g| g.clears.clone()).unwrap_or_default(),
        "days_left": first.map(|g| (g.ends_at - now).div_euclid(DAY_MS)),
        "ends_at": first.map(|g| g.ends_at),
        "ending": ending.iter().map(|g| g.resets_left).fold(0, u32::saturating_add),
        "grant": first.map(|g| &g.id),
        // Beside `account`, `label` is the account's label on this route, so the grant's has a name of its own.
        "grant_label": first.map(|g| &g.label),
        "resets_left": block.map_or(0, |block| resets_left(block, now)),
    });
    // Dated from the end, so a restart keeps the date, and never from before the grant existed.
    let since = first.map(|g| g.starts_at.max(g.ends_at - threshold));
    (since, detail)
}

/// The five conditions the ledger's hourly fold wrote: one per pool for `shed_no_runway` and one per OAuth account for
/// `meter_drift`, `wall_reached`, `destination_spent` and `slowed_long`, each holding where a row names its subject,
/// with the row's `since` and its detail, so `destination_spent` ends where the fold read a `window_cleared` after the
/// spent window. A row whose pool the snapshot holds gains `setting_values`, that pool's value of each setting the
/// row's `setting` names, since the ledger reads no registry. A `wall_reached` or a `destination_spent` row that names
/// no pool takes the values of the pool its account sits in at the read, where the account sits in exactly one pool
/// that the registry holds. A holding `wall_reached` of an account the registry holds gains `reset`, its entry in
/// `wall_resets`, from the account's stored limit resets and the windows the usage service reads at their limit for it.
/// Both are joined at each read. A subject the registry no longer holds keeps its row's condition, labeled by its id
/// and opening nothing, until the fold no longer writes the row.
fn routing_conditions(
    snapshot: &RegistrySnapshot,
    pools_of: &HashMap<String, Vec<String>>,
    accounts: &[(AccountRow, AccountExtras)],
    rows: &[RoutingCondition],
    wall_resets: &HashMap<&str, serde_json::Value>,
) -> Vec<Condition> {
    // The first row per kind and subject answers, as a scan in order finds it.
    let mut by_subject: HashMap<(RoutingKind, &str), &RoutingCondition> = HashMap::new();
    for r in rows {
        by_subject
            .entry((r.kind, r.subject_id.as_str()))
            .or_insert(r);
    }
    let row = |kind: RoutingKind, id: &str| by_subject.get(&(kind, id)).copied();
    let detail_of = |row: Option<&RoutingCondition>,
                     cleared: serde_json::Value,
                     account_pool: Option<&PoolRow>| {
        let Some(row) = row else {
            return cleared;
        };
        let mut detail = row.detail.clone();
        let pool = match row.pool_id.as_deref() {
            Some(id) => snapshot.pool(id),
            None => account_pool,
        };
        if let Some(pool) = pool {
            let values: serde_json::Map<String, serde_json::Value> = detail["setting"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|name| {
                    let name = name.as_str()?;
                    let value = match name {
                        SHED_CAP_SETTING => json!(shed_cap(pool)),
                        SLOW_DOWN_STRETCH_SETTING => {
                            json!(pool.slow_down.slow_down_stretch_seconds)
                        }
                        FIVE_HOUR_CEILING_SETTING => json!(pool.five_hour_ceiling),
                        WEEKLY_CEILING_SETTING => json!(pool.weekly_ceiling),
                        _ => return None,
                    };
                    Some((name.to_string(), value))
                })
                .collect();
            detail["setting_values"] = serde_json::Value::Object(values);
        }
        detail
    };
    let mut out = Vec::new();
    let pools = with_orphans(
        snapshot
            .pools()
            .map(|pool| (pool.id.clone(), pool.label.clone())),
        rows.iter()
            .filter(|r| r.kind == RoutingKind::ShedNoRunway)
            .map(|r| r.subject_id.as_str()),
    );
    for (pool_id, label, live) in pools {
        let held = row(RoutingKind::ShedNoRunway, &pool_id);
        out.push(condition_for(
            Kind::ShedNoRunway,
            Subject::new(SubjectKind::Pool, pool_id.clone(), label),
            live.then_some(pool_id.as_str()),
            held.is_some(),
            held.map(|r| r.since),
            detail_of(
                held,
                json!({ "accounts": [], "rounds": 0, "setting": CEILING_SETTINGS }),
                None,
            ),
        ));
    }
    let account_kinds = [
        (
            Kind::MeterDrift,
            json!({ "effective": null, "source": null, "windows": [] }),
        ),
        (
            Kind::WallReached,
            json!({
                "early_ms": null,
                "projection_error": null,
                "setting": [],
                "walls": 0,
                "windows": [],
            }),
        ),
        (
            Kind::DestinationSpent,
            json!({ "fits": {}, "moves": 0, "setting": [], "windows": [] }),
        ),
        (
            Kind::SlowedLong,
            json!({
                "bar_ms": null,
                "held": 0,
                "held_ms": 0,
                "open": false,
                "setting": SLOW_SETTINGS,
                "spans": 0,
            }),
        ),
    ]
    .map(|(kind, cleared)| (kind, kind.routing(), cleared));
    let subjects = with_orphans(
        accounts
            .iter()
            .filter(|(a, _)| a.kind == AccountKind::Oauth)
            .map(|(a, _)| (a.id.clone(), a.label.clone())),
        rows.iter()
            .filter(|r| {
                account_kinds
                    .iter()
                    .any(|(_, routing, _)| *routing == Some(r.kind))
            })
            .map(|r| r.subject_id.as_str()),
    );
    for (account_id, label, live) in subjects {
        let pools = pools_of
            .get(&account_id)
            .map(Vec::as_slice)
            .unwrap_or_default();
        // A list's first id would be an arbitrary pick, since `account_pools` lists an account's pools in hash order.
        // Only an account the registry holds in exactly one pool names the pool whose values a row with none reads.
        let account_pool = match pools {
            [only] if live => snapshot.pool(only),
            _ => None,
        };
        for (kind, routing, cleared) in &account_kinds {
            let held = routing.and_then(|routing| row(routing, &account_id));
            // The wall and the spent destination alone: a `meter_drift` row names no setting, and a `slowed_long`
            // row carries the pool of its newest span.
            let fallback =
                account_pool.filter(|_| matches!(kind, Kind::WallReached | Kind::DestinationSpent));
            let mut detail = detail_of(held, cleared.clone(), fallback);
            if *kind == Kind::WallReached && held.is_some() {
                // Joined at each read, as `setting_values` is: the fold writes the wall once an hour, so a member
                // written there would offer a reset for up to an hour after it was used.
                if let Some(reset) = wall_resets.get(account_id.as_str()) {
                    detail["reset"] = reset.clone();
                }
            }
            out.push(account_condition(
                *kind,
                Subject::new(SubjectKind::Account, account_id.clone(), label.clone()),
                pools,
                live,
                held.is_some(),
                held.map(|r| r.since),
                detail,
            ));
        }
    }
    out
}

/// The wall's `reset` member: the first grant in the block's order that is usable now and clears a window that reads
/// at its limit now, with those windows. The row's own `windows` name the day's spent windows whatever they read
/// now, so the join reads none of them.
fn wall_reset(
    block: &LimitResets,
    at_limit: &BTreeSet<String>,
    now: i64,
) -> Option<serde_json::Value> {
    block
        .grants
        .iter()
        .zip(grant_states(block, now))
        .find_map(|(grant, state)| {
            let clears: Vec<&String> = grant
                .clears
                .iter()
                .filter(|window| at_limit.contains(*window))
                .collect();
            (state.state == GrantStatus::Usable && !clears.is_empty())
                .then(|| json!({ "clears": clears, "grant": grant.id, "label": grant.label }))
        })
}
