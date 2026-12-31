//! The running process: the store and the credential manager the listeners share, and the drain that ends them.

use std::future::Future;
use std::io::IsTerminal;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context};
use axum::Router;
use phoebis_admin::{
    AdminState, Claims, EngineFacts, FeaturesView, OldTotals, PairingVault, Readiness, Sessions,
    SettingsView,
};
use phoebis_attention::FeatureCaFacts;
use phoebis_bus::Bus;
use phoebis_ledger::{
    metrics_router, usage_router, LedgerConfig, LedgerDb, Metrics, Pricing, QuotaPoll,
};
use phoebis_oauth::{CredentialManager, PairingSessions, UsageService};
use phoebis_relay::{
    Accounting, CatalogService, Limits, ListenLimits, LiveAcceptor, Relay, ShutdownMark,
    REFRESH_TICK,
};
use phoebis_session_engine::{
    companion_router, events_router, spawn_actions, spawn_observer, Engine, EngineParts,
    KeepaliveTiming, SessionCaps, PERSIST_INTERVAL,
};
use phoebis_store::permissions::data_dir_of;
use phoebis_store::{StorageKey, Store};
use phoebis_transport::control::{ControlClient, ResolveFuture, Resolver};
use phoebis_transport::pool::Pool;
use phoebis_transport::{connector_builder, trust_extra_ca, Plane};
use tokio::task::JoinSet;

use crate::config::{Config, RoutingConfig, StatsConfig, StorageConfig, UpstreamConfig};
use crate::feature_ca::{self, CaFacts, FeatureCa, FeatureLeaves, FEATURE_HOSTS};
use crate::tls::PublicListener;
use crate::{listen, tls};

/// The whole shutdown's budget: every bounded phase takes what remains of it in order, so a phase that overran
/// leaves the next less and the process ends inside the unit's stop grace whatever stalled. The session memory's
/// flush and the store close run whatever the clock reads.
const SHUTDOWN_BUDGET: Duration = Duration::from_secs(35);

/// The listeners' drain of in-flight requests, capped below the budget so a stream that outlives it still leaves the
/// phases after it the rest: the ledger's queued records and the router task's acknowledged writes land rather than
/// end with the runtime.
const LISTENER_DRAIN: Duration = Duration::from_secs(30);

/// A first TLS handshake on a cold host runs well under this, and a stalled one costs at most twice it plus the
/// one-second wait between the two tries before the 502.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// The relay's own ceiling on a silent upstream, above any client's wait: Claude Code 2.1.296 aborts a stream
/// after 180 s without a byte and gives the head 180 s plus 1 s per 32 KiB of body under its own 600 s cap, so,
/// with its watchdog on, the client leaves no later than these two guards, which catch a dead upstream behind a
/// client that already left.
const HEAD_TIMEOUT: Duration = Duration::from_secs(600);
/// The longest gap between two stream events, and the longest wait for the client to take one piece of its answer.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// A domain check runs under this one bound from its arrival, over its wait for a place, its send and its answer, so a
/// check whose caller left frees its place by then at the latest.
const DOMAIN_CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// A check above either count waits for a place rather than being refused, since the clients behind one remote proxy
/// share one source address.
const DOMAIN_CHECKS_PER_SOURCE: usize = 4;
const DOMAIN_CHECKS_TOTAL: usize = 16;

/// Five sessions at the client's most, with 25 watches and 25 presence connections each.
const KEY_SOCKETS: usize = 256;
/// Half of the listener's connections, so the keyed calls keep the other half.
const SOCKETS_TOTAL: usize = 2_048;
/// A deleted key, a disconnect of the account, a moved selection and a stop of an account's features each end the open
/// sockets they reach within this time.
const SOCKET_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// Past the client's own 80 s of silence, and four of the upstream's pings. It ends a socket whose two sides went
/// silent. On Linux it is also the kernel's bound on the bytes a socket's client leaves unacknowledged, or that wait
/// unsent behind a client that takes none, which ends the sockets whose client died without a close under the DNS
/// redirect, where no proxy's TCP keepalive finds one.
const SOCKET_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

// A completion is published on every path, the handler's drop guard included, so an in-flight entry silent this
// long belongs to a stream the relay itself ended at its idle timeout. Three waits can follow each other, each up to
// that timeout: on the client to take a piece, on the upstream for the next one, and on the client again to take the
// error that ends a failed answer. The assembler's TTL must outwait the three in a row, or a still-open stream would be
// aged out from under a request that has not finished.
const _: () = assert!(phoebis_ledger::IN_FLIGHT_TTL_MS as u128 > 3 * IDLE_TIMEOUT.as_millis());

/// A stream that has not reached its first committing event by then is forwarded as it stands, because the
/// caller is waiting and a longer hold buys no better verdict.
const HOLD_TIMEOUT: Duration = Duration::from_secs(30);

const HTTPS_PORT: u16 = 443;

/// A connection that has not sent a request head by then is holding a slot for nothing; the caps keep a
/// flood of such connections from taking the listener's descriptors with it.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);
const PROXY_MAX_CONNECTIONS: usize = 4_096;
const ADMIN_MAX_CONNECTIONS: usize = 256;
const METRICS_MAX_CONNECTIONS: usize = 64;

/// An upstream connection idle for longer than this is likely to have been closed at the other end already,
/// and reusing it costs a failed write and a retry.
const POOL_IDLE_TTL: Duration = Duration::from_secs(60);
const POOL_MAX_IDLE: usize = 8;

/// A models list is one small request; a host that has not answered by then is not going to.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(10);

/// An unreachable resolver must not hold a request for longer than this per lookup of an upstream or catalog
/// host.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// A pairing session lives ten minutes, so a sweep this often frees an abandoned exchange within a minute
/// of the deadline it can no longer meet.
const SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// A feature certificate is due a day ahead of its end, so a step this often issues it again some 23 hours early, and
/// a failed step leaves the current one serving for many more tries.
const FEATURE_RENEWAL_INTERVAL: Duration = Duration::from_secs(3_600);

/// An unattended browser must not keep an admin session usable, and no session outlives the day it was
/// opened on. A login that asks to stay lives by its signed token's 30 days instead.
const SESSION_ABSOLUTE: Duration = Duration::from_secs(43_200);
const SESSION_IDLE: Duration = Duration::from_secs(900);

/// Builds every component from the configuration, serves the proxy, the admin and the metrics listener, and the
/// feature listener where the file has its block, until `shutdown` resolves, then drains, the drain's deadline written
/// to `deadline`.
pub async fn run_until(
    config: Config,
    shutdown: impl Future<Output = ()>,
    deadline: &ShutdownDeadline,
) -> anyhow::Result<()> {
    init_tracing();
    // Read here rather than carried on `Config`, so a configuration read without the service's environment holds no
    // stand-in secret a start could serve under.
    let admin_secret = crate::config::from_env(&config.admin.secret_env)?;
    let profile = profile();

    let key = load_storage_key(&config.storage)?;
    let clock = phoebis_store::wall_clock();
    let store = Arc::new(
        Store::open(&config.storage.path, &key, clock.clone())
            .with_context(|| format!("opening the store at {}", config.storage.path.display()))?,
    );
    tracing::info!(database = %config.storage.path.display(), "store opened");
    // Ahead of the recovery below, so the refresh it settles and the quarantine it lands reach the ledger as rows.
    let mirror_baseline = phoebis_ledger::MirrorBaseline::read(&store);

    let extra_ca = match &config.upstream.extra_ca_pem {
        None => None,
        Some(path) => Some((
            path,
            std::fs::read_to_string(path)
                .with_context(|| format!("reading upstream.extra_ca_pem {}", path.display()))?,
        )),
    };
    let mut inference_builder = connector_builder(profile, Plane::Inference)?;
    let mut control_builder = connector_builder(profile, Plane::Control)?;
    if let Some((path, pem)) = &extra_ca {
        trust_extra_ca(&mut inference_builder, pem)
            .with_context(|| format!("upstream.extra_ca_pem {}", path.display()))?;
        trust_extra_ca(&mut control_builder, pem)
            .with_context(|| format!("upstream.extra_ca_pem {}", path.display()))?;
    }

    let feature_ca = open_feature_ca(&config, clock())?;
    let resolver = resolver_for(&config.upstream);
    let control = Arc::new(ControlClient::new(
        profile,
        control_builder.build(),
        resolver.clone(),
    ));
    let manager = Arc::new(CredentialManager::new(
        store.clone(),
        control.clone(),
        profile,
        clock.clone(),
    ));
    for account_id in manager.recover_on_start()? {
        tracing::warn!(
            account = %account_id,
            "a token refresh was in flight when this process last stopped, so the account needs pairing again"
        );
    }
    let pool = Arc::new(Pool::new(
        inference_builder.build(),
        resolver,
        POOL_MAX_IDLE,
        POOL_IDLE_TTL,
    ));
    let monotonic = monotonic_clock();
    let usage = Arc::new(UsageService::new(
        manager.clone(),
        control.clone(),
        profile,
        config.usage.refresh_concurrency,
        clock.clone(),
        monotonic,
    ));
    // Loaded ahead of the routing task, which prices every burn through it from its first renewal on.
    let pricing = Arc::new(load_pricing(&config.stats)?);
    // One copy of the subscription cost model for every reader: the router's burn rates, band and share pricer, the
    // keepalive's settlements and the admin's session burn and settings echo.
    let tables = Arc::new(load_plan_tables(&config.stats)?);
    let revisions = pricing.revisions();
    let started = clock();
    let router_task = phoebis_routing::spawn(
        store.clone(),
        clock.clone(),
        router_config(revisions.clone(), tables.clone(), &config.routing, started),
    )?;
    let bus = Bus::new();
    let ledger_db = Arc::new(LedgerDb::open(&config.stats.ledger_path).with_context(|| {
        format!(
            "opening the ledger at {}",
            config.stats.ledger_path.display()
        )
    })?);
    log_ledger_opened(&config.stats.ledger_path, &revisions, started);
    // Rows from before the rollup key carried a generation are stamped with each live key's own, once. The ledger
    // task must not write before this, or a fresh row could collide with a stamped one. An id that had a holder
    // before this one starts at its own creation, so the earlier holder's rows stay unstamped. A ledger stamped
    // before skips the registry read, which only the stamp uses.
    if !phoebis_ledger::key_generations_reconciled(&ledger_db)
        .context("reading whether the ledger's key generations were stamped")?
    {
        let load = store
            .load_registry()
            .context("reading the keys for the ledger's generation stamp")?;
        let reused: std::collections::HashSet<&str> =
            load.reused_key_ids.iter().map(String::as_str).collect();
        let live_keys: Vec<phoebis_ledger::LiveKeyLifetime> = load
            .keys
            .iter()
            .map(|k| phoebis_ledger::LiveKeyLifetime {
                id: k.id.clone(),
                created_at: k.created_at,
                reused: reused.contains(k.id.as_str()),
            })
            .collect();
        let stamped = phoebis_ledger::reconcile_key_generations(&ledger_db, &live_keys)
            .context("stamping key generations onto the ledger's earlier rows")?;
        if stamped > 0 {
            tracing::info!(
                rows = stamped,
                "stamped key generations onto rollup rows written before the column existed"
            );
        }
    }
    phoebis_ledger::mark_fold_rules(&ledger_db)
        .context("marking the fold rules this build applies")?;
    let refolded = phoebis_ledger::refold_rules(
        &ledger_db,
        config.stats.retention_days,
        config.stats.rollup_retention_days,
        clock(),
    )
    .context("re-folding the requests folded before a fold rule")?;
    if refolded > 0 {
        tracing::info!(
            requests = refolded,
            "re-folded the requests folded before a fold rule of this build"
        );
    }
    let refolded = phoebis_ledger::refold_bands(
        &ledger_db,
        &revisions,
        config.stats.retention_days,
        config.stats.rollup_retention_days,
        clock(),
    )
    .context("re-folding the rollup rows whose prompt-length band moved")?;
    if refolded > 0 {
        tracing::info!(
            requests = refolded,
            "re-folded the requests whose prompt-length band moved"
        );
    }
    let unmarked = phoebis_ledger::unmark_rebanded_sessions(&ledger_db, &revisions)
        .context("clearing the session totals whose prompt-length band moved")?;
    if unmarked > 0 {
        tracing::info!(
            sessions = unmarked,
            "cleared the session totals whose prompt-length band moved, for the ledger task to sum again"
        );
    }
    let backfilled = phoebis_ledger::backfill_serving_facts(&ledger_db)
        .context("filling the serving attempt's facts on the request rows written before the columns existed")?;
    if backfilled.written > 0 || backfilled.left > 0 {
        tracing::info!(
            written = backfilled.written,
            left = backfilled.left,
            "filled the serving attempt's facts on request rows written before the columns existed"
        );
    }
    let metrics = Arc::new(Metrics::new());
    let session_expiry = Duration::from_secs(config.sessions.expire_after_seconds);
    let ledger = phoebis_ledger::spawn(
        ledger_db.clone(),
        pricing.clone(),
        tables.clone(),
        store.clone(),
        &bus,
        router_task.clone(),
        clock.clone(),
        metrics.clone(),
        LedgerConfig {
            retention_days: config.stats.retention_days,
            rollup_retention_days: config.stats.rollup_retention_days,
            // A stored title's or project's instant trails its session's last report by the wait for the engine's next
            // save, and an agents set's instant by up to one hour more, which `purge_companion_facts` allows for in its
            // cut. A pass inside that lag would cut the title of a session that reported within its expiry, and a
            // title is reported once. Ten save intervals cover a save that waits or fails and lands at a later
            // interval, and the wait stays far below the pass's own interval. The add saturates, since
            // `sessions.expire_after_seconds` has no upper bound.
            session_facts_kept_for: session_expiry.saturating_add(PERSIST_INTERVAL * 10),
            start_version: Some(env!("CARGO_PKG_VERSION").into()),
            mirror_baseline: Some(mirror_baseline),
            ..LedgerConfig::default()
        },
    );
    // The first purge announces the downtime's clock resets and wind-downs: held until here, its rows reach the
    // mirror and land behind the start row, whose gap they would otherwise date.
    router_task.release_purge().await;
    let readiness = Arc::new(Readiness {
        ledger: ledger.clone(),
        router: router_task.clone(),
        store: store.clone(),
    });
    let startup = Duration::from_secs(config.routing.startup_fetch_seconds);
    let catalog = Arc::new(CatalogService::new(
        store.clone(),
        manager.clone(),
        pool.clone(),
        router_task.clone(),
        clock.clone(),
        DISCOVERY_TIMEOUT,
        startup,
    ));
    catalog.set_on_change(Arc::new({
        let ledger = ledger.clone();
        move |change| ledger.on_catalog_change(&change)
    }));
    let mark = ShutdownMark::default();
    let relay = Relay::new(
        store.clone(),
        manager.clone(),
        pool.clone(),
        router_task.clone(),
        clock.clone(),
        Limits {
            body_budget_bytes: config.proxy.body_budget_bytes,
            body_capture_max_hours: config.stats.body_capture_max_hours,
            body_read_timeout: Duration::from_secs(config.proxy.body_read_seconds),
            connect_timeout: CONNECT_TIMEOUT,
            cooldown_fallback: Duration::from_secs(config.routing.cooldown_fallback_seconds),
            domain_check_timeout: DOMAIN_CHECK_TIMEOUT,
            domain_checks_per_source: DOMAIN_CHECKS_PER_SOURCE,
            domain_checks_total: DOMAIN_CHECKS_TOTAL,
            head_timeout: HEAD_TIMEOUT,
            hold_timeout: HOLD_TIMEOUT,
            idle_timeout: IDLE_TIMEOUT,
            key_body_reads: config.proxy.key_body_reads,
            key_sockets: KEY_SOCKETS,
            max_request_bytes: config.proxy.max_request_bytes,
            model_rejection: Duration::from_secs(config.routing.model_rejection_seconds),
            socket_check_interval: SOCKET_CHECK_INTERVAL,
            socket_idle_timeout: SOCKET_IDLE_TIMEOUT,
            sockets_total: SOCKETS_TOTAL,
            upstream_gzip: config.proxy.upstream_gzip,
        },
        catalog.clone(),
    )
    .with_bus(bus.clone())
    .with_readiness({
        let readiness = readiness.clone();
        Arc::new(move || readiness.dead())
    })
    .with_accounting({
        let ledger = ledger.clone();
        Arc::new(move |counts: bool| Accounting {
            behind: if counts {
                ledger.admission().behind
            } else {
                ledger.behind()
            },
        })
    })
    .with_shutdown_mark(mark.clone())
    .with_signed_placeholder(config.proxy.sign_cch_placeholder)
    .with_profile_name(profile.name)
    .with_session_memory(
        config.sessions.memory_cap,
        Duration::from_secs(config.sessions.memory_idle_seconds),
    )
    .with_memory_store(
        store.clone(),
        Duration::from_secs(u64::from(config.sessions.memory_retention_days) * 86_400),
    );
    let relay = Arc::new(match &feature_ca {
        Some((_, ca)) => relay.with_feature_ca(ca.facts().pem.clone().into()),
        None => relay,
    });
    let memory_flush = relay
        .clone()
        .spawn_memory_flush(phoebis_relay::MEMORY_FLUSH_INTERVAL);
    // Read at the start beside the keepalive's timing, so a test's variable has to outlive the start alone.
    let budget_total = shutdown_budget();
    let drain_timeout = listener_drain();
    let keepalive = Engine::new(EngineParts {
        bus: bus.clone(),
        clock: clock.clone(),
        ledger: ledger.clone(),
        limits: config.keepalive.clone(),
        max_request_bytes: config.proxy.max_request_bytes,
        metrics: metrics.clone(),
        pricing: pricing.clone(),
        relay: relay.clone(),
        router: router_task.clone(),
        session_caps: SessionCaps {
            max_agents: config.sessions.max_agents,
            max_sessions: config.sessions.max_sessions,
        },
        session_expiry,
        store: store.clone(),
        tables: tables.clone(),
        timing: KeepaliveTiming::for_start(),
    });
    let keepalive_flush = keepalive.clone().spawn_persist_flush(PERSIST_INTERVAL);
    // The sessions, recipes and counters the last process saved, back before the scheduler's first tick.
    keepalive.load_persisted().await;
    // Empty here because the attention reader and the admin state take it before the pairs load below. The load fills
    // it before any listener binds, so nothing reads it empty.
    let tls_live = tls::LiveSet::new();
    let (attention, mut attention_handles) =
        phoebis_attention::spawn(phoebis_attention::AttentionParts {
            bus: bus.clone(),
            clock: clock.clone(),
            engine: Arc::new(EngineFacts {
                engine: keepalive.clone(),
            }),
            feature_ca: feature_ca.as_ref().map(|(_, ca)| FeatureCaFacts {
                cert_file: ca.facts().cert_file.clone(),
                not_after_ms: ca.facts().leaf.not_after_ms,
            }),
            ledger: Some(ledger.clone()),
            limit_reset_warning_days: config.usage.limit_reset_warning_days,
            router: router_task.clone(),
            store: store.clone(),
            tls: Some(tls_live.clone()),
            usage: Some(usage.clone()),
        });
    let observer = spawn_observer(keepalive.clone());
    let actions = spawn_actions(keepalive.clone(), router_task.subscribe_actions());
    // Captured here so the metrics listener reads the engine's agent counts on every scrape without depending
    // on the session engine's crate.
    let keepalive_gauge_source = keepalive.gauge_source();
    let vault = Arc::new(PairingVault::new());
    let pairing = Arc::new(PairingSessions::new());
    let sessions = Arc::new(
        Sessions::new(SESSION_IDLE, SESSION_ABSOLUTE, admin_secret, store.clone())
            .context("reading the admin session epoch from the store")?,
    );
    // The admin state takes the manager; the shutdown drains its refreshes after the admin listener is gone.
    let refreshes = manager.clone();
    let claims = Arc::new(Claims::default());
    let admin = Arc::new(AdminState {
        store,
        manager,
        usage,
        pairing: pairing.clone(),
        control: control.clone(),
        profile,
        sessions: sessions.clone(),
        clock: clock.clone(),
        tls: config.admin.tls.is_some(),
        tls_reload: Some(tls_live.clone()),
        vault: vault.clone(),
        started_at: (clock)(),
        build: crate::BUILD_COMMIT,
        router: router_task.clone(),
        catalog: catalog.clone(),
        body_capture_max_hours: config.stats.body_capture_max_hours,
        session_expiry,
        non_companion_idle: Duration::from_secs(config.sessions.non_companion_idle_seconds),
        bus: bus.clone(),
        ledger: ledger.clone(),
        old_totals: OldTotals::default(),
        metrics: metrics.clone(),
        pricing: pricing.clone(),
        tables: tables.clone(),
        settings: Arc::new(settings_view(
            &config,
            feature_ca
                .as_ref()
                .map(|(listen, ca)| (*listen, ca.facts())),
        )),
        // Cloned rather than moved: the local binding still serves the companion router and the shutdown
        // sequence below.
        engine: keepalive.clone(),
        attention: attention.clone(),
        readiness,
        claims: claims.clone(),
    });

    // Each step of the start that can fail stands ahead of the first call that can reach the upstream. A start that
    // fails behind such a call returns with a token refresh in flight, and the open attempt of that refresh costs the
    // account its pairing at the next start.
    // Read before any bind, so a pair the start cannot serve refuses with its line and no port is taken.
    let proxy_tls = tls::load(PublicListener::Proxy, &config.proxy.tls)?;
    let admin_tls = tls::load(PublicListener::Admin, &config.admin.tls)?;
    for (listener, serving) in [
        (PublicListener::Proxy, &proxy_tls),
        (PublicListener::Admin, &admin_tls),
    ] {
        if let tls::Serving::Tls(loaded) = serving {
            tracing::info!(listener = listener.name(), names = ?loaded.leaf.names, not_after = %loaded.leaf.not_after, "serving TLS");
        }
        for warning in tls::warnings(serving) {
            tracing::warn!("{warning}");
        }
    }
    let loaded_at = clock();
    let proxy_live = live_pair(proxy_tls, loaded_at);
    let admin_live = live_pair(admin_tls, loaded_at);
    let proxy_acceptor = acceptor(&proxy_live);
    let admin_acceptor = acceptor(&admin_live);
    tls_live.fill(vec![
        (PublicListener::Proxy, proxy_live),
        (PublicListener::Admin, admin_live),
    ]);
    // Issued before any bind as the pairs are read, so a certificate the start cannot issue refuses with its line and
    // no port is taken. The listener joins no reload, since it has no pair of the operator's to read again.
    let features = match feature_ca {
        None => None,
        Some((listen, ca)) => {
            let ca = Arc::new(ca);
            let leaves = FeatureLeaves::issue(Arc::clone(&ca), clock.clone())?;
            let acceptor = Arc::new(LiveAcceptor::new(tls::feature_acceptor(&leaves)?));
            tracing::info!(
                listener = "features",
                names = ?FEATURE_HOSTS,
                ca_fingerprint = %ca.facts().fingerprint,
                ca_not_after = %ca.facts().leaf.not_after,
                "serving TLS"
            );
            Some((listen, leaves, acceptor))
        }
    };
    let proxy_listener = bind("proxy.listen", config.proxy.listen).await?;
    let admin_listener = bind("admin.listen", config.admin.listen).await?;
    let metrics_listener = bind("stats.metrics_listen", config.stats.metrics_listen).await?;
    let features = match features {
        Some((listen, leaves, acceptor)) => Some((
            listen,
            bind("features.listen", listen).await?,
            leaves,
            acceptor,
        )),
        None => None,
    };
    // Spawned behind the binds, since its first tick can send a saved probe.
    let scheduler_tick = keepalive.spawn_scheduler();

    // The ports are bound by now and nothing accepts yet, so the first request finds the dated ids and the samples in
    // place, and a connection made during the fetches waits. Each half bounds its upstream fetches by the same clock,
    // and the quota half's ledger reads of the spend resets run ahead of that bound. What is still running at the bound
    // finishes in the background. The store and the usage service live in the admin state by now.
    let quota = QuotaPoll {
        ledger: ledger.clone(),
        router: router_task.clone(),
        store: admin.store.clone(),
        tables: tables.clone(),
        usage: admin.usage.clone(),
    };
    let (prefetched, sampled) = tokio::join!(catalog.prefetch(), quota.sample_all(startup));
    tracing::info!(
        catalogs_landed = prefetched.landed,
        catalogs_failed = prefetched.failed,
        catalogs_pending = prefetched.pending,
        samples_reported = sampled.reported,
        samples_failed = sampled.failed,
        samples_pending = sampled.pending,
        samples_paused = sampled.paused,
        bound_seconds = config.routing.startup_fetch_seconds,
        "startup fetch finished"
    );
    // Started only now: the startup step has just read every account, so the scheduler's first slots lie one
    // interval plus their phase from here. The ledger aborts it before its channel closes.
    ledger.track(quota.spawn());
    let refresh = catalog.spawn_refresh(
        Duration::from_secs(config.routing.catalog_refresh_seconds),
        REFRESH_TICK,
    );
    tracing::info!(
        proxy = %tls::url(&config.proxy.tls, config.proxy.listen),
        admin = %tls::url(&config.admin.tls, config.admin.listen),
        metrics = %tls::url(&None, config.stats.metrics_listen),
        // An `Option` records nothing at `None`, so the line names no feature listener on a router without one.
        features = features
            .as_ref()
            .map(|(listen, ..)| tracing::field::display(tls::feature_url(*listen))),
        profile = profile.name,
        "listening"
    );
    if phoebis_ui::is_placeholder() {
        tracing::warn!(
            "this build carries no web UI, so the admin listener serves a placeholder page"
        );
    }

    // The admin routes carry their full `/admin/...` paths, so they are merged rather than nested.
    let admin_app = Router::new()
        .merge(phoebis_admin::router(admin))
        .merge(phoebis_ui::router());
    // An exchange nobody confirms holds a credential bundle in memory, and only this sweep frees one whose
    // pairing session has run out; an ended pairing and an expired admin session would otherwise stay in their
    // maps until the process ends.
    let sweeper = {
        let clock = clock.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(SWEEP_INTERVAL);
            loop {
                tick.tick().await;
                let now = clock();
                let exchanges = vault.sweep(now);
                let pairings = pairing.sweep(now);
                let admin_sessions = sessions.sweep(now);
                if exchanges + pairings + admin_sessions > 0 {
                    tracing::debug!(
                        exchanges,
                        pairings,
                        admin_sessions,
                        "ended pairings and expired admin sessions dropped"
                    );
                }
            }
        })
    };
    let (renewal, features) = features
        .map(|(_, listener, mut leaves, acceptor)| {
            let live = Arc::clone(&acceptor);
            let renewal = tokio::spawn(async move {
                let mut tick = tokio::time::interval(FEATURE_RENEWAL_INTERVAL);
                loop {
                    tick.tick().await;
                    if let Err(error) = tls::renew_feature_certificates(&mut leaves, &live) {
                        tracing::warn!(
                            %error,
                            "the feature listener's certificates were not renewed, so the listener keeps the acceptor \
                             it had and the next tick runs the whole step again"
                        );
                    }
                }
            });
            (renewal, (listener, acceptor))
        })
        .unzip();
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let proxy_stop = stop_rx.clone();
    let limits = |max_connections| ListenLimits {
        drain_timeout,
        header_read_timeout: HEADER_READ_TIMEOUT,
        max_connections,
    };
    // The relayed surface wraps every connection to preserve the caller's original header spelling. The admin and
    // metrics listeners serve a plain tower service on the same accept loop, under the same header read timeout and
    // connection cap.
    let mut servers: JoinSet<std::io::Result<()>> = JoinSet::new();
    let proxy_task = servers
        .spawn(phoebis_relay::serve(
            proxy_listener,
            relay.clone(),
            events_router(keepalive.clone())
                .merge(companion_router(keepalive.clone()))
                .merge(usage_router(
                    ledger_db.clone(),
                    router_task.clone(),
                    clock.clone(),
                    pricing.clone(),
                )),
            proxy_stop,
            limits(PROXY_MAX_CONNECTIONS),
            proxy_acceptor,
        ))
        .id();
    let admin_task = servers
        .spawn(listen::serve(
            "admin",
            admin_listener,
            admin_app,
            stop_rx.clone(),
            limits(ADMIN_MAX_CONNECTIONS),
            admin_acceptor,
        ))
        .id();
    let features_task = features.map(|(listener, acceptor)| {
        servers
            .spawn(phoebis_relay::serve_features(
                listener,
                relay.clone(),
                Arc::clone(&control),
                &profile.features,
                stop_rx.clone(),
                limits(PROXY_MAX_CONNECTIONS),
                acceptor,
            ))
            .id()
    });
    servers.spawn(listen::serve(
        "metrics",
        metrics_listener,
        metrics_router(
            metrics.clone(),
            router_task.clone(),
            pricing.clone(),
            bus.clone(),
            clock.clone(),
            Duration::from_secs(config.routing.cooldown_fallback_seconds),
            Some(keepalive_gauge_source),
            Some(attention.gauge_source()),
            Some(ledger.clone()),
        ),
        stop_rx,
        limits(METRICS_MAX_CONNECTIONS),
        None,
    ));
    // The set holds the listeners alone, so a task that is none of the proxy's, the admin's and the feature listener's
    // is the metrics listener.
    let listener_of = |id| {
        if id == proxy_task {
            "proxy"
        } else if id == admin_task {
            "admin"
        } else if Some(id) == features_task {
            "features"
        } else {
            "metrics"
        }
    };

    // The set yields each task once, so a listener that ends on its own is read here and the drain below joins the
    // others alone.
    tokio::pin!(shutdown);
    let early_error = tokio::select! {
        () = &mut shutdown => None,
        Some(joined) = servers.join_next_with_id() => {
            let (id, result): (tokio::task::Id, Listened) = match joined {
                Ok((id, served)) => (id, Ok(served)),
                Err(error) => (error.id(), Err(error)),
            };
            let listener = listener_of(id);
            tracing::error!(
                listener,
                "a listener ended on its own, so the process shuts down"
            );
            Some(anyhow!("the {listener} listener ended on its own: {result:?}"))
        }
    };
    tracing::info!("shutting down");
    let budget = deadline.start(budget_total);
    let _ = stop.send(true);
    // The attention arm's state dies with the process, so nothing the drain completes is worth reading into it. The
    // stop is synchronous and sits outside the timed block, so it has run whatever the block does.
    attention_handles.stop();
    let listeners = async {
        // The scheduler stops and its probes end before the listeners drain: a probe runs through the relay,
        // which the drain is about to drop. The engine quiesces first, so no update lands after the state it saves,
        // then drains its probes, saves, and clears last, so the clear takes nothing unsaved. The flusher is joined
        // rather than aborted: the quiesce ended its loop, and a flush it had in flight ran to its end under the
        // flush lock ahead of the shutdown's own.
        keepalive.shutdown().await;
        if let Err(error) = keepalive_flush.await {
            tracing::warn!(%error, "the session engine's flush task did not end cleanly");
        }
        tracing::info!("the session engine's last flush ran");
        let mut served = Ok(());
        while let Some(joined) = servers.join_next().await {
            served = served.and(drained(joined));
        }
        served
    };
    // The outer bound keeps the constant, longer than any test drain, so a listener's own cut is never the abort
    // path's.
    let served = match budget
        .bound_within("listeners", LISTENER_DRAIN, listeners)
        .await
    {
        Some(served) => served,
        None => {
            tracing::warn!("requests were still in flight when the drain window closed");
            // Ahead of the abort, so every end it causes books the router's own cut.
            mark.store(true, Ordering::SeqCst);
            servers.abort_all();
            Ok(())
        }
    };
    let served = match early_error {
        Some(error) => Err(error),
        None => served,
    };
    // The stop lets the arm finish the event in hand; whatever is left of it ends before the bus closes.
    attention_handles.abort();
    // The bus closes further down, so the observer is still subscribed on both paths and this ends it.
    observer.abort();
    // The engine's own router handle holds the broadcast of the actions open, so only this ends the task, which holds
    // the engine that the drop below releases.
    actions.abort();
    scheduler_tick.abort();
    sweeper.abort();
    if let Some(renewal) = renewal {
        renewal.abort();
    }
    // The engine holds an Arc<Relay>, so dropping the relay alone would not release the pool's last holder.
    drop(keepalive);
    // The listeners are done, while a relayed body runs on its own task. A cut connection drops its body channel's
    // receiver, so the body task ends at its next send and publishes its completion, which the ledger and the
    // memory below are still alive to take. A body task blocked on an upstream read waits for the relay's idle
    // timeout, and what the listeners left of the budget is what a shutdown gives it.
    budget.bound("bodies", relay.drain_bodies()).await;
    // The periodic flusher is aborted and joined, and a flush it had in flight runs to its end on the
    // blocking pool under the memory's flush lock, so the last flush queues behind it and an older batch
    // never follows a newer one to the store. The last flush lands after the listeners drained, so every
    // request that committed reaches the store.
    memory_flush.abort();
    if let Err(error) = memory_flush.await {
        // The abort above is the expected end; anything else is a flusher that died on its own, which means
        // the flushes between its last one and this shutdown never ran.
        if !error.is_cancelled() {
            tracing::warn!(%error, "the session memory's flush task did not end cleanly");
        }
    }
    relay.flush_memory().await;
    tracing::info!("the session memory's last flush ran");
    // Idle upstream connections live in the pool, so nothing closes them until the last holder lets go.
    drop(relay);
    // Stopped ahead of the tracked fills and retries below, so no tick still due starts a fill after they join.
    refresh.abort();
    // A retry sleeping its backoff would otherwise hold the store past this function's return.
    budget.bound("catalog", catalog.shutdown()).await;
    drop(catalog);
    // A claim of a limit reset cannot be taken back, so each one on its way folds its answer and hands over its event
    // while the store and the ledger are open. The manager is still open too, since a claim takes its token there.
    budget.bound("limit reset claims", claims.drain()).await;
    // A refresh the usage service or the catalog started dies with the runtime otherwise, and the next start
    // quarantines the account for a lost answer that was only unjoined. The drain closes the manager before it
    // takes its set, so a refresh asked for later, as the ledger's quota poll may until the ledger stops below, is
    // refused rather than started outside the set. Its own bound counts inside what the budget has left.
    refreshes.drain_within(budget.remaining()).await;
    // The last Bus handle on the normal path: the relay's, the admin state's, and the metrics router's
    // clones went with their tasks, so the subscribers' queues close here. The ledger then drains off its
    // stop watch before the router task, the last writer of the registry, shuts down.
    drop(bus);
    // The ledger's event mirror reads routing state, so it stops before the task that answers it.
    match budget.bound("ledger", ledger.shutdown()).await {
        Some(Err(error)) => tracing::warn!(%error, "the ledger task had already stopped"),
        None => tracing::warn!(
            "the ledger's last write was still running when the shutdown budget ran out, so the process ends without it"
        ),
        Some(Ok(())) => {}
    }
    drop(ledger_db);
    // The router task is the last writer: a pin or a cooldown the relay acknowledged reaches the store while
    // this waits, rather than dying with the process.
    match budget.bound("router", router_task.shutdown()).await {
        Some(Err(error)) => tracing::warn!(%error, "the router task had already stopped"),
        None => tracing::warn!(
            "the routing state's last registry write was still running when the shutdown budget ran out, so the \
             process ends without it"
        ),
        Some(Ok(())) => {}
    }
    drop(pool);
    served
}

/// The clock the hold on an account's usage reads ends on, in milliseconds from this call. On Linux it reads the boot
/// clock, which counts a suspend of the host, so a hold set ahead of one ends with the upstream's own wait. Elsewhere
/// it counts from an `Instant`. Either source is monotonic, so a step of the wall clock moves no hold.
#[cfg(target_os = "linux")]
fn monotonic_clock() -> phoebis_oauth::MonotonicClock {
    let boot_ms = || {
        let mut at = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `at` is a valid `timespec` that the call fills, and the clock id is a constant of the system.
        let read = unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut at) };
        // No host the build supports fails the read: the clock stands since Linux 2.6.39, and the toolchain needs 3.2.
        assert!(read == 0, "reading the boot clock CLOCK_BOOTTIME failed");
        phoebis_routing::saturating_ms(Duration::new(at.tv_sec as u64, at.tv_nsec as u32))
    };
    let origin = boot_ms();
    Arc::new(move || boot_ms().saturating_sub(origin))
}

#[cfg(not(target_os = "linux"))]
fn monotonic_clock() -> phoebis_oauth::MonotonicClock {
    let origin = std::time::Instant::now();
    Arc::new(move || phoebis_routing::saturating_ms(origin.elapsed()))
}

/// The routing task's burn prices and peak band: the model's two share tables, its 5-hour and its 7-day share per
/// token on its anchor tier per regime, and its band, and for dollars the revision of `prices`, the list
/// `Pricing::load` chose, that is in force at the start `now`, the share of an account's window a completed request
/// consumed, and the share per second a pin's burn consumes, both priced through the model on the account's tier, the
/// Pro share of a window a pin's rewrite spends, priced on the anchor tier whatever the account's, the factor that
/// turns a model week's share into one of the 7-day window, and whether `prices` lists a model. Every closure that
/// prices does so under the regime of the entrypoint it is handed, the base one for `None`. The `BurnRates` tables and
/// the measured windows are read at `now` and fixed for the life of the process, so a pending revision reaches them at
/// the next start, while the two shares, the regime list, the equivalent, the model week's factor and whether a model
/// is listed read at each call's instant under the revision in force then.
fn router_config(
    prices: Arc<phoebis_ledger::PriceRevisions>,
    tables: Arc<phoebis_ledger::PlanTables>,
    routing: &RoutingConfig,
    now: i64,
) -> phoebis_routing::RouterConfig {
    let band = tables.clone();
    let measured = tables.clone();
    let rate_tables = tables.clone();
    let equivalent_tables = tables.clone();
    let week_tables = tables.clone();
    let segment_tables = tables.clone();
    let regime_tables = tables.clone();
    phoebis_routing::RouterConfig {
        band: phoebis_routing::BandWeight::new(move |window, entrypoint, at| {
            band.band_factor(window, entrypoint, at)
        }),
        rates: tables.burn_rates(prices.in_force(now), now),
        share: phoebis_routing::SharePricer::new(
            move |window, entrypoint, tier, model, usage, at| {
                tables.share_at(window, entrypoint, tier, model, usage, at)
            },
        )
        .with_measured(move |window| measured.measured(window, now))
        .with_rate(move |window, entrypoint, tier, model, burn, at| {
            rate_tables.share_rate_at(window, entrypoint, tier, model, burn, at)
        })
        // The pick prices at its own instant, so the revision, the band and the anchor row all read there.
        .with_equivalent(move |window, entrypoint, model, usage, at| {
            equivalent_tables.equivalent_at(window, entrypoint, model, usage, at, at, at)
        })
        .with_week_factor(move |window, at| week_tables.week_factor(window, at))
        .with_band_segments(move |window, entrypoint, from, to| {
            segment_tables.band_segments(window, entrypoint, from, to)
        })
        .with_regimes(move |at| regime_tables.regimes_at(at))
        .with_listed(move |model, at| prices.in_force(at).price(model).is_some()),
        cooldown_fallback: Duration::from_secs(routing.cooldown_fallback_seconds),
        funding_retry: Duration::from_secs(300.min(routing.model_rejection_seconds)),
        // Released once the ledger's mirror subscribed and the start row is recorded, below.
        hold_first_purge: true,
        ..phoebis_routing::RouterConfig::default()
    }
}

/// The start's `ledger opened` line. It names the `effective` of the first entry taking effect after the one in force
/// at the start, as its file wrote it, and nothing when none is. The tables built at the start take that entry only at
/// the next one, so an operator reads in the log what a restart changes.
fn log_ledger_opened(
    ledger: &std::path::Path,
    revisions: &phoebis_ledger::PriceRevisions,
    started: i64,
) {
    tracing::info!(
        ledger = %ledger.display(),
        pricing = %revisions.in_force(started).effective,
        pricing_revisions = revisions.len(),
        // An `Option` records nothing at `None`, so the line names no next entry while nothing is held.
        pricing_next = revisions
            .pending(started)
            .map(|next| tracing::field::display(&next.effective)),
        "ledger opened"
    );
}

fn settings_view(
    config: &Config,
    features: Option<(std::net::SocketAddr, &CaFacts)>,
) -> SettingsView {
    SettingsView {
        api_prices_path: config
            .stats
            .api_prices_path
            .as_ref()
            .map(|p| p.display().to_string()),
        features: features.map(|(listen, ca)| FeaturesView {
            ca_expires: ca.leaf.not_after_ms,
            ca_fingerprint: ca.fingerprint.clone(),
            ca_pem: ca.pem.clone(),
            listen: listen.to_string(),
        }),
        ledger_path: config.stats.ledger_path.display().to_string(),
        limit_reset_warning_days: config.usage.limit_reset_warning_days,
        metrics_listen: config.stats.metrics_listen.to_string(),
        proxy_listen: config.proxy.listen.to_string(),
        proxy_tls: config.proxy.tls.is_some(),
        retention_days: config.stats.retention_days,
        rollup_retention_days: config.stats.rollup_retention_days,
        storage_path: config.storage.path.display().to_string(),
        subscription_costs_path: config
            .stats
            .subscription_costs_path
            .as_ref()
            .map(|p| p.display().to_string()),
    }
}

/// The listener's pair as the router serves it, for what `tls::load` answered: `None` is plain HTTP.
fn live_pair(serving: tls::Serving, now: i64) -> Option<tls::Live> {
    match serving {
        tls::Serving::Plain => None,
        tls::Serving::Tls(loaded) => Some(tls::Live::new(loaded, now)),
    }
}

/// The client build the router relays as, which the start serves and `check-config` names.
pub fn profile() -> &'static phoebis_profile::Profile {
    phoebis_profile::claude_code_2_1_352_linux_x64()
}

/// The storage key, refused under the line the start and `check-config` both print.
pub fn load_storage_key(storage: &StorageConfig) -> anyhow::Result<StorageKey> {
    StorageKey::from_file(&storage.encryption_key_file).with_context(|| {
        format!(
            "reading storage.encryption_key_file {}",
            storage.encryption_key_file.display()
        )
    })
}

/// The feature CA with the block's listen address where the file has a `features` block, opened before any listener
/// binds so a CA the start cannot use refuses with its line and no port is taken. Without the block nothing reads the
/// data directory's CA files.
fn open_feature_ca(
    config: &Config,
    now: i64,
) -> anyhow::Result<Option<(std::net::SocketAddr, FeatureCa)>> {
    let Some(block) = &config.features else {
        return Ok(None);
    };
    let (ca, created) = FeatureCa::open(data_dir_of(&config.storage.path), now)?;
    let facts = ca.facts();
    if created {
        tracing::info!(
            cert_file = %facts.cert_file.display(),
            fingerprint = %facts.fingerprint,
            "feature CA created"
        );
    }
    for warning in feature_ca::warnings(facts) {
        tracing::warn!("{warning}");
    }
    Ok(Some((block.listen, ca)))
}

/// The price table, from `stats.api_prices_path` or built in, refused under the line the start and `check-config`
/// both print.
pub fn load_pricing(stats: &StatsConfig) -> anyhow::Result<Pricing> {
    let path = stats.api_prices_path.as_deref();
    Pricing::load(path).with_context(|| {
        format!(
            "loading the price table from {}",
            file_or(path, "the built-in table")
        )
    })
}

/// The subscription cost model, from `stats.subscription_costs_path` or built in, refused under the line the start and
/// `check-config` both print.
pub fn load_plan_tables(stats: &StatsConfig) -> anyhow::Result<phoebis_ledger::PlanTables> {
    let path = stats.subscription_costs_path.as_deref();
    phoebis_ledger::PlanTables::load(path).with_context(|| {
        format!(
            "loading the subscription cost model from {}",
            file_or(path, "the built-in model")
        )
    })
}

/// Where a table is loaded from, for a refusal's line: the file, or the built-in one's name.
fn file_or(path: Option<&std::path::Path>, built_in: &str) -> String {
    path.map_or_else(|| built_in.to_owned(), |path| path.display().to_string())
}

/// Binds `addr`, refused under the line that names the configuration key holding it.
async fn bind(key: &str, addr: std::net::SocketAddr) -> anyhow::Result<tokio::net::TcpListener> {
    tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {key} {addr}"))
}

/// The accept loop's acceptor: the pair's own, so a reload reaches the loop.
fn acceptor(live: &Option<tls::Live>) -> tls::Acceptor {
    live.as_ref().map(tls::Live::acceptor)
}

/// One listener's outcome: the task either panicked or the serve future itself failed.
type Listened = Result<std::io::Result<()>, tokio::task::JoinError>;

fn drained(result: Listened) -> anyhow::Result<()> {
    Ok(result??)
}

/// The shutdown's one deadline, which every bounded phase reads from the same start.
struct ShutdownBudget {
    deadline: tokio::time::Instant,
}

impl ShutdownBudget {
    fn start(total: Duration) -> ShutdownBudget {
        ShutdownBudget {
            deadline: tokio::time::Instant::now() + total,
        }
    }

    /// What is left, zero once the deadline passed.
    fn remaining(&self) -> Duration {
        self.deadline
            .saturating_duration_since(tokio::time::Instant::now())
    }

    /// `phase` bounded by the deadline: `None` when it ran out, with one warn line naming the phase and the seconds
    /// it was given. The future is polled once before the deadline is read, so a phase that is done at its first poll
    /// still answers once nothing remains, and a stop it starts there is at least asked for.
    async fn bound<F: Future>(&self, phase: &'static str, future: F) -> Option<F::Output> {
        self.bound_within(phase, self.remaining(), future).await
    }

    /// `bound`, with the phase given at most `within` of what remains, so a phase that can run long leaves the phases
    /// after it the rest of the budget.
    async fn bound_within<F: Future>(
        &self,
        phase: &'static str,
        within: Duration,
        future: F,
    ) -> Option<F::Output> {
        let now = tokio::time::Instant::now();
        let deadline = self.deadline.min(now + within);
        let given = deadline.saturating_duration_since(now);
        match tokio::time::timeout_at(deadline, future).await {
            Ok(output) => Some(output),
            Err(_) => {
                tracing::warn!(
                    phase,
                    seconds = given.as_secs(),
                    "the shutdown budget ran out before this phase ended, so it was cut"
                );
                None
            }
        }
    }
}

/// The shutdown budget's end on the process clock, set when the budget starts. A phase the budget cut leaves its
/// writer running on a blocking thread, and a runtime dropped as it is waits for that thread without a bound, so
/// `main` stops the runtime within what is left of the budget.
#[derive(Clone, Debug, Default)]
pub struct ShutdownDeadline(Arc<std::sync::OnceLock<std::time::Instant>>);

impl ShutdownDeadline {
    /// What the runtime's teardown may wait at `now`: zero once the deadline passed, and the whole budget when no
    /// shutdown started, as for a start that failed.
    pub fn remaining_at(&self, now: std::time::Instant) -> Duration {
        match self.0.get() {
            Some(deadline) => deadline.saturating_duration_since(now),
            None => shutdown_budget(),
        }
    }

    fn start(&self, total: Duration) -> ShutdownBudget {
        let budget = ShutdownBudget::start(total);
        let _ = self.0.set(budget.deadline.into_std());
        budget
    }
}

/// The budget a shutdown starts with. Under the `debug-hooks` feature, which only the router's own test build turns
/// on, `PHOEBIS_DEBUG_SHUTDOWN_BUDGET_SECONDS` replaces it, so an end-to-end case sees a stalled stop end in seconds.
fn shutdown_budget() -> Duration {
    #[cfg(feature = "debug-hooks")]
    if let Some(seconds) = std::env::var("PHOEBIS_DEBUG_SHUTDOWN_BUDGET_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_secs(seconds);
    }
    SHUTDOWN_BUDGET
}

/// The listeners' own drain. Under the `debug-hooks` feature, which only the router's own test build turns on,
/// `PHOEBIS_DEBUG_LISTENER_DRAIN_SECONDS` replaces it, so an end-to-end case sees the proxy listener's own cut in
/// seconds. The budget's outer bound keeps `LISTENER_DRAIN`, longer than any test drain.
fn listener_drain() -> Duration {
    #[cfg(feature = "debug-hooks")]
    if let Some(seconds) = std::env::var("PHOEBIS_DEBUG_LISTENER_DRAIN_SECONDS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    {
        return Duration::from_secs(seconds);
    }
    LISTENER_DRAIN
}

fn resolver_for(upstream: &UpstreamConfig) -> Resolver {
    if let Some(addr) = upstream.resolve_override {
        // Every host goes to the one address, which is how a lab upstream stands in for the real one.
        return Arc::new(move |_| Box::pin(async move { vec![addr] }) as ResolveFuture);
    }
    // The control plane and the relay ask for a name once per new connection rather than per request. The
    // port travels with the authority the caller passes in; a bare host defaults to 443.
    Arc::new(move |authority: &str| {
        let (host, port) = match split_authority(authority) {
            Some(split) => split,
            // A bracketed v6 literal carries its brackets here too, and no resolver takes them.
            None => (
                authority.trim_start_matches('[').trim_end_matches(']'),
                HTTPS_PORT,
            ),
        };
        let (host, port) = (host.to_string(), port);
        Box::pin(async move {
            // Bounded: an unreachable resolver must not hold a request for the resolver's own timeout.
            let lookup = tokio::time::timeout(
                RESOLVE_TIMEOUT,
                tokio::net::lookup_host((host.as_str(), port)),
            );
            match lookup.await {
                Ok(Ok(addrs)) => addrs.collect(),
                _ => Vec::new(),
            }
        })
    })
}

/// `host:port` or `[v6]:port`; `None` when there is no port.
fn split_authority(authority: &str) -> Option<(&str, u16)> {
    let (host, port) = authority.rsplit_once(':')?;
    if host.contains(':') && !host.starts_with('[') {
        return None;
    }
    Some((
        host.trim_start_matches('[').trim_end_matches(']'),
        port.parse().ok()?,
    ))
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    let mut log = tracing_subscriber::fmt()
        .with_env_filter(filter)
        // A closed terminal takes stdout and stderr. The report of a failed write goes to stderr through `eprintln!`,
        // which panics there and would cut the drain.
        .log_internal_errors(false);
    // `with_ansi(true)` would override `NO_COLOR`, which the formatter's default reads.
    if !std::io::stdout().is_terminal() {
        log = log.with_ansi(false);
    }
    // Two runs in one process, as the tests do it, must not take the process down over the second one.
    let _ = log.try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monday 2026-09-21 at 14:00 UTC: the start the tests build the router's tables at.
    const START: i64 = 1_789_999_200_000;

    #[test]
    fn the_router_config_prices_a_windows_share_through_the_shipped_plan_tables() {
        let tables = phoebis_ledger::PlanTables::shipped();
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables.clone()),
            &RoutingConfig::default(),
            START,
        );
        let usage = phoebis_routing::PinUsage {
            input: 1_000,
            cache_read: 10_000,
            write_5m: 100,
            write_1h: 200,
            output: 500,
        };
        let tier = "default_claude_max_20x";
        // Monday 2026-09-21 at 14:00 UTC, inside the peak band.
        let at = 1_789_999_200_000;
        assert_eq!(
            config.share.price(
                phoebis_routing::FIVE_HOUR,
                None,
                tier,
                "claude-opus-5-5",
                usage,
                at
            ),
            tables.share_at(
                phoebis_routing::FIVE_HOUR,
                None,
                tier,
                "claude-opus-5-5",
                usage,
                at
            ),
            "the 5-hour share is weighed by the band at the completion"
        );
        for window in [phoebis_routing::SEVEN_DAY, phoebis_routing::SEVEN_DAY_FABLE] {
            assert_eq!(
                config
                    .share
                    .price(window, None, tier, "claude-opus-5-5", usage, at),
                tables.share_at(window, None, tier, "claude-opus-5-5", usage, at),
                "{window}"
            );
            assert!(config.share.measured(window), "{window}");
        }
        assert!(
            !config.share.measured("seven_day_opus"),
            "the router reads the tables' own answer on a model week they do not measure"
        );
        let burn = phoebis_store::PinBurn {
            cache_read: 100.0,
            input: 10.0,
            output: 5.0,
            write_1h: 2.0,
            write_5m: 1.0,
        };
        for window in [
            phoebis_routing::FIVE_HOUR,
            phoebis_routing::SEVEN_DAY,
            phoebis_routing::SEVEN_DAY_FABLE,
        ] {
            let rate = config
                .share
                .rate(window, None, tier, "claude-opus-5-5", &burn, at);
            assert_eq!(
                rate,
                tables.share_rate_at(window, None, tier, "claude-opus-5-5", &burn, at),
                "a pin's burn on {window} is priced through the same tables"
            );
            assert!(rate.is_some_and(|rate| rate > 0.0), "{window}");
        }
        assert!(config
            .share
            .price(
                phoebis_routing::FIVE_HOUR,
                None,
                tier,
                "claude-opus-5-5",
                usage,
                at
            )
            .is_some_and(|share| share > 0.0));
        assert_eq!(
            config.share.price(
                phoebis_routing::FIVE_HOUR,
                None,
                "no_such_tier",
                "claude-opus-5-5",
                usage,
                at
            ),
            None,
            "a tier the model does not size prices at no share"
        );
        assert_eq!(
            config.share.price(
                phoebis_routing::FIVE_HOUR,
                None,
                tier,
                "claude-mystery-2",
                usage,
                at
            ),
            None,
            "the shipped model places Mystery 2 in no tier, so nothing weighs it"
        );
    }

    /// The equivalent prices on the anchor tier through the model week's own capacity factor, so on tables whose Fable
    /// week holds a quarter of the 7-day window's capacity, a write's Fable-week figure reads four times its 7-day one.
    /// The test model's regime `desk` holds twice the base 5-hour capacity on the anchor Pro tier, so outside the band
    /// a write under it reads half the base figure.
    #[test]
    fn the_router_configs_equivalent_closure_prices_a_write_through_the_tables() {
        let quarter_week = phoebis_ledger::test_tables::first_entry_costs_text().replacen(
            "seven_day_fable: {of: seven_day, capacity_factor: 0.5}",
            "seven_day_fable: {of: seven_day, capacity_factor: 0.25}",
            1,
        );
        let tables = phoebis_ledger::PlanTables {
            revisions: phoebis_ledger::CostRevisions::from_yaml(&quarter_week)
                .expect("the test cost model parses"),
            path: None,
            source: "test".into(),
        };
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables),
            &RoutingConfig::default(),
            START,
        );
        let write = phoebis_routing::PinUsage {
            write_5m: 1_000,
            write_1h: 500,
            ..Default::default()
        };
        let model = "claude-fable-5-1";
        let at = START;
        let week = config
            .share
            .equivalent(phoebis_routing::SEVEN_DAY, None, model, write, at);
        let fable_week =
            config
                .share
                .equivalent(phoebis_routing::SEVEN_DAY_FABLE, None, model, write, at);
        assert!(
            fable_week
                .zip(week)
                .is_some_and(|(fable_week, week)| week > 0.0
                    && (fable_week - 4.0 * week).abs() < 1e-12),
            "the Fable week's factor of a quarter reads four times the 7-day figure: {fable_week:?} against {week:?}"
        );
        // Monday 2026-09-21 at 20:00 UTC, outside the test model's band.
        let out_of_band = 1_790_020_800_000;
        let five_hour = |entrypoint: Option<&str>| {
            config.share.equivalent(
                phoebis_routing::FIVE_HOUR,
                entrypoint,
                model,
                write,
                out_of_band,
            )
        };
        assert!(
            five_hour(Some("desk"))
                .zip(five_hour(None))
                .is_some_and(|(desk, base)| base > 0.0 && (desk / base - 0.5).abs() < 1e-12),
            "the equivalent prices under the regime its entrypoint names: {:?} against {:?}",
            five_hour(Some("desk")),
            five_hour(None)
        );
        let shipped = phoebis_ledger::PlanTables::shipped();
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(shipped.clone()),
            &RoutingConfig::default(),
            START,
        );
        for window in [
            phoebis_routing::FIVE_HOUR,
            phoebis_routing::SEVEN_DAY,
            phoebis_routing::SEVEN_DAY_FABLE,
        ] {
            assert_eq!(
                config.share.equivalent(window, None, model, write, at),
                shipped.equivalent_at(window, None, model, write, at, at, at),
                "the closure answers the tables' equivalent on {window}"
            );
        }
    }

    /// The test model's regime `desk` holds twice the base 5-hour capacity on the Ultra tier
    /// (`default_claude_max_20x`), and the base's band halves the base capacity while the regime keeps its own, so
    /// outside the band every figure under the regime is half the base one, and inside it the band weighs the base
    /// alone.
    #[test]
    fn the_router_config_passes_the_entrypoint_through_every_closure_and_builds_the_regime_tables()
    {
        let tables = phoebis_ledger::PlanTables {
            revisions: phoebis_ledger::CostRevisions::from_yaml(
                &phoebis_ledger::test_tables::first_entry_costs_text(),
            )
            .expect("the test model parses"),
            path: None,
            source: "test".to_string(),
        };
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables),
            &RoutingConfig::default(),
            START,
        );
        let usage = phoebis_routing::PinUsage {
            input: 1_000,
            ..Default::default()
        };
        let burn = phoebis_store::PinBurn {
            input: 10.0,
            ..Default::default()
        };
        let (tier, model) = ("default_claude_max_20x", "claude-opus-5-5");
        // Monday 2026-09-21 at 14:00 and at 20:00 UTC, inside and outside the test model's band.
        let (in_band, out_of_band) = (1_789_999_200_000, 1_790_020_800_000);
        let half = |under: Option<f64>, base: Option<f64>| {
            under
                .zip(base)
                .is_some_and(|(under, base)| base > 0.0 && (under / base - 0.5).abs() < 1e-12)
        };
        let five_hour = phoebis_routing::FIVE_HOUR;
        assert!(
            half(
                config
                    .share
                    .price(five_hour, Some("desk"), tier, model, usage, out_of_band),
                config
                    .share
                    .price(five_hour, None, tier, model, usage, out_of_band)
            ),
            "a request's charge prices under its regime"
        );
        assert!(
            half(
                config
                    .share
                    .rate(five_hour, Some("desk"), tier, model, &burn, out_of_band),
                config
                    .share
                    .rate(five_hour, None, tier, model, &burn, out_of_band)
            ),
            "a pin's burn prices under its regime"
        );
        let input =
            |entrypoint| config.rates.five_hour.for_entrypoint(entrypoint).rows[model].input;
        assert!(
            half(input(Some("desk")), input(None)),
            "the burn table of the regime ranks its pins at half the base rate"
        );
        assert_eq!(
            config.rates.five_hour.for_entrypoint(Some("pane")),
            config.rates.five_hour.for_entrypoint(Some("desk")),
            "every entrypoint the regime lists reads its table"
        );
        assert_eq!(
            config.band.at(five_hour, Some("desk"), in_band),
            1.0,
            "the regime carries no band"
        );
        assert_eq!(
            config.band.at(five_hour, None, in_band),
            2.0,
            "the base band halves the base capacity"
        );
        // Monday 2026-09-21 at 12:00 UTC, the test model's band opening.
        let (opens, hour) = (1_789_992_000_000, 3_600_000);
        let segments = |entrypoint| {
            config
                .share
                .band_segments(five_hour, entrypoint, opens - hour, opens + hour)
                .iter()
                .map(|segment| (segment.from, segment.to, segment.weight))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            segments(None),
            [(opens - hour, opens, 1.0), (opens, opens + hour, 2.0)],
            "the base band cuts a span across its opening"
        );
        assert_eq!(
            segments(Some("desk")),
            [(opens - hour, opens + hour, 1.0)],
            "the regime's span reads one segment"
        );
    }

    #[test]
    fn the_router_config_retries_a_funding_mark_after_the_shorter_of_five_minutes_and_the_model_rejection_interval(
    ) {
        let config = |routing: &RoutingConfig| {
            router_config(
                Arc::new(phoebis_ledger::PriceRevisions::shipped()),
                Arc::new(phoebis_ledger::PlanTables::shipped()),
                routing,
                START,
            )
            .funding_retry
        };
        assert_eq!(
            config(&RoutingConfig {
                model_rejection_seconds: 120,
                ..RoutingConfig::default()
            }),
            Duration::from_secs(120)
        );
        assert_eq!(
            config(&RoutingConfig::default()),
            Duration::from_secs(300),
            "the default model rejection interval is longer than five minutes"
        );
    }

    /// The week's band factor is 1 in the shipped model; a file that bands the week reaches the router's 7-day
    /// share through the completion the router hands the model, with no change to the router.
    #[test]
    fn the_router_config_weighs_a_banded_week_by_the_band_at_the_completion() {
        let banded_week = phoebis_ledger::test_tables::first_entry_costs_text().replacen(
            "capacity_factor: {five_hour: 0.5, seven_day: 1}",
            "capacity_factor: {five_hour: 0.5, seven_day: 0.5}",
            1,
        );
        let tables = phoebis_ledger::PlanTables {
            revisions: phoebis_ledger::CostRevisions::from_yaml(&banded_week)
                .expect("the banded week parses"),
            path: None,
            source: "test".to_string(),
        };
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables.clone()),
            &RoutingConfig::default(),
            START,
        );
        let usage = phoebis_routing::PinUsage {
            input: 1_000,
            ..Default::default()
        };
        let tier = "default_claude_max_20x";
        // Monday 2026-09-21 at 14:00 and at 20:00 UTC.
        let (in_band, out_of_band) = (1_789_999_200_000, 1_790_020_800_000);
        let week = |at| {
            config.share.price(
                phoebis_routing::SEVEN_DAY,
                None,
                tier,
                "claude-opus-5-5",
                usage,
                at,
            )
        };
        assert_eq!(
            week(in_band),
            tables.share_at(
                phoebis_routing::SEVEN_DAY,
                None,
                tier,
                "claude-opus-5-5",
                usage,
                in_band
            ),
            "the router prices the week as the model it loaded does at the completion"
        );
        assert!(
            week(in_band)
                .zip(week(out_of_band))
                .is_some_and(|(inside, outside)| inside > outside),
            "a week charge inside the band weighs more than one outside it: {:?} against {:?}",
            week(in_band),
            week(out_of_band)
        );
    }

    #[test]
    fn the_router_config_prices_the_burn_through_the_cost_models_five_hour_rates_and_the_price_table(
    ) {
        let revisions = Arc::new(phoebis_ledger::PriceRevisions::shipped());
        let prices = revisions.in_force(START);
        let tables = phoebis_ledger::PlanTables::shipped();
        let config = router_config(
            revisions.clone(),
            Arc::new(tables.clone()),
            &RoutingConfig::default(),
            START,
        );
        let usage = phoebis_routing::PinUsage {
            input: 1_000,
            cache_read: 10_000,
            write_5m: 100,
            write_1h: 200,
            output: 500,
        };
        let prompt = usage.input + usage.cache_read + usage.write_5m + usage.write_1h;
        // Monday 2026-09-21 at 14:00 and at 20:00 UTC.
        let (in_band, out_of_band) = (1_789_999_200_000, 1_790_020_800_000);
        let share = config
            .rates
            .five_hour
            .base
            .price("claude-opus-5-5", usage, prompt)
            .expect("a priced model");
        let expected = tables
            .share_at(
                phoebis_routing::FIVE_HOUR,
                None,
                "default_claude_ai",
                "claude-opus-5-5",
                usage,
                out_of_band,
            )
            .unwrap();
        assert!(
            (share - expected).abs() < 1e-15,
            "the 5-hour table is the anchor tier's share per token, unweighed by the band: {share} against {expected}"
        );
        assert_ne!(
            share,
            phoebis_routing::RateTable::unit()
                .price("claude-opus-5-5", usage, prompt)
                .expect("a priced model"),
            "the share table, not the unit table's token count"
        );
        assert_eq!(
            (
                config
                    .rates
                    .five_hour
                    .base
                    .price("claude-sonnet-4-5", usage, prompt),
                tables.share_at(
                    phoebis_routing::FIVE_HOUR,
                    None,
                    "default_claude_ai",
                    "claude-sonnet-4-5",
                    usage,
                    out_of_band,
                )
            ),
            (None, None),
            "a model the cost model has no weight for prices nothing, as the meter charges it nothing, though its \
             model tier has a weighted model"
        );
        assert_eq!(
            config.rates.five_hour.base.price("gpt-5", usage, prompt),
            None,
            "the share table prices no model the cost model does not list"
        );
        assert!(
            config
                .rates
                .dollars
                .price("gpt-5", usage, prompt)
                .is_some_and(|usd| usd > 0.0),
            "the dollar table keeps its dearest-price fallback"
        );
        let usd = prices
            .estimate(
                "claude-sonnet-5",
                phoebis_ledger::Speed::Standard,
                phoebis_routing::PinUsage {
                    input: 1_000,
                    cache_read: 10_000,
                    write_5m: 100,
                    write_1h: 200,
                    output: 500,
                },
            )
            .unwrap()
            .total();
        assert!(
            (config
                .rates
                .dollars
                .price("claude-sonnet-5", usage, prompt)
                .expect("a priced model")
                - usd)
                .abs()
                < 1e-12,
            "the dollar table prices a usage as the price table estimates it"
        );
        let fast_usd = prices
            .estimate(
                "claude-opus-5-5",
                phoebis_ledger::Speed::Fast,
                phoebis_routing::PinUsage {
                    input: 1_000,
                    cache_read: 10_000,
                    write_5m: 100,
                    write_1h: 200,
                    output: 500,
                },
            )
            .unwrap()
            .total();
        assert!(
            (config
                .rates
                .fast
                .price("claude-opus-5-5", usage, prompt)
                .expect("a priced model")
                - fast_usd)
                .abs()
                < 1e-12,
            "the fast table prices a usage as the price table estimates a fast answer"
        );
        let banded = config.band.at(phoebis_routing::FIVE_HOUR, None, in_band);
        assert_eq!(
            banded,
            tables.band_factor(phoebis_routing::FIVE_HOUR, None, in_band),
            "the router weighs the band as the model it loaded does"
        );
        assert_eq!(
            config
                .band
                .at(phoebis_routing::FIVE_HOUR, None, out_of_band),
            1.0
        );
        assert!(
            banded > 1.0,
            "a charge inside the band weighs more than one outside it: {banded}"
        );
    }

    /// The routing task's 5-hour burn rates are built once at the start, so a cost revision dated after the start is
    /// held for the next one: the rates read the cost entry in force at the start and never the held entry's doubled
    /// weights.
    #[test]
    fn the_router_config_reads_the_cost_revision_in_force_at_the_start_and_not_a_pending_one() {
        let held = phoebis_ledger::test_tables::SUBSCRIPTION_COSTS
            .replace("effective: 2026-02-01", "effective: 2099-01-01");
        let tables = phoebis_ledger::PlanTables {
            revisions: phoebis_ledger::CostRevisions::from_yaml(&held)
                .expect("the list with a held entry parses"),
            path: None,
            source: "test".to_string(),
        };
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables.clone()),
            &RoutingConfig::default(),
            START,
        );
        let in_force = tables.revisions.in_force(START);
        let pending = tables
            .revisions
            .pending(START)
            .expect("the 2099 entry is held at the start");
        assert_eq!(
            (in_force.effective.as_str(), pending.effective.as_str()),
            ("2026-01-01", "2099-01-01")
        );
        let opus = |table: &phoebis_routing::RateTable| table.rates_for("claude-opus-5-5", 0);
        let burn = opus(&config.rates.five_hour.base);
        assert_eq!(
            burn,
            opus(&in_force.rate_table(phoebis_routing::FIVE_HOUR, None)),
            "the burn rates are the entry in force at the start"
        );
        assert_ne!(
            burn,
            opus(&pending.rate_table(phoebis_routing::FIVE_HOUR, None)),
            "the held entry waits for the next start"
        );
    }

    /// On tables whose second entry holds the Fable week at a quarter of the 7-day window and whose first holds it at
    /// half, a start inside the first entry reads the second entry's factor once that entry takes effect.
    #[test]
    fn the_router_config_reads_a_model_weeks_factor_under_the_revision_in_force_at_each_call() {
        use phoebis_ledger::test_tables::{FEBRUARY_2026, JANUARY_2026, SUBSCRIPTION_COSTS};
        let half = "seven_day_fable: {of: seven_day, capacity_factor: 0.5}";
        let mut costs = SUBSCRIPTION_COSTS.to_string();
        let second = costs
            .rfind(half)
            .expect("the second entry names the Fable week");
        costs.replace_range(
            second..second + half.len(),
            "seven_day_fable: {of: seven_day, capacity_factor: 0.25}",
        );
        let tables = phoebis_ledger::PlanTables {
            revisions: phoebis_ledger::CostRevisions::from_yaml(&costs)
                .expect("the test cost model parses"),
            path: None,
            source: "test".to_string(),
        };
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables),
            &RoutingConfig::default(),
            JANUARY_2026,
        );
        let factor = |at| {
            config
                .share
                .week_factor(phoebis_routing::SEVEN_DAY_FABLE, at)
        };
        assert_eq!(
            factor(JANUARY_2026),
            Some(0.5),
            "the entry in force at the start"
        );
        assert_eq!(
            factor(FEBRUARY_2026),
            Some(0.25),
            "the entry in force at the call, which took effect after the start"
        );
    }

    /// On tables whose second entry names the regime `booth` beside the first entry's `desk`, a start inside the first
    /// entry reads both regimes once the second entry takes effect, each by name with its entrypoints sorted.
    #[test]
    fn the_router_config_reads_the_regimes_under_the_revision_in_force_at_each_call() {
        use phoebis_ledger::test_tables::{FEBRUARY_2026, JANUARY_2026, SUBSCRIPTION_COSTS};
        let mut costs = SUBSCRIPTION_COSTS.to_string();
        // The second entry's `desk` block ends the file, so `booth` lands behind it and out of the sorted order.
        costs.push_str(
            "      booth: {entrypoints: [kiosk, booth], capacity: \
             {default_claude_ai: {five_hour: 10, seven_day: 62.5}}, \
             peak: {capacity_factor: {five_hour: 1, seven_day: 1}}}\n",
        );
        let tables = phoebis_ledger::PlanTables {
            revisions: phoebis_ledger::CostRevisions::from_yaml(&costs)
                .expect("the test cost model parses"),
            path: None,
            source: "test".to_string(),
        };
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::shipped()),
            Arc::new(tables),
            &RoutingConfig::default(),
            JANUARY_2026,
        );
        assert_eq!(
            config.share.regimes(JANUARY_2026),
            [(
                "desk".to_string(),
                vec!["desk".to_string(), "pane".to_string()]
            )],
            "the entry in force at the start"
        );
        assert_eq!(
            config.share.regimes(FEBRUARY_2026),
            [
                (
                    "booth".to_string(),
                    vec!["booth".to_string(), "kiosk".to_string()]
                ),
                (
                    "desk".to_string(),
                    vec!["desk".to_string(), "pane".to_string()]
                ),
            ],
            "the entry in force at the call, which took effect after the start"
        );
    }

    /// The list's second entry, in force from 2026-02-01T00:00:00Z, adds `claude-late-1`, and the start lies inside the
    /// first entry.
    #[test]
    fn router_config_lists_a_model_from_its_entrys_instant_on() {
        const LATE_ROW: &str = "\
revisions:
  - effective: 2026-01-01
    models:
      claude-early-1: {input: 2, cache_write_5m: 3, cache_write_1h: 4, cache_read: 1, output: 10}
  - effective: 2026-02-01
    models:
      claude-early-1: {input: 2, cache_write_5m: 3, cache_write_1h: 4, cache_read: 1, output: 10}
      claude-late-1: {input: 2, cache_write_5m: 3, cache_write_1h: 4, cache_read: 1, output: 10}
";
        let config = router_config(
            Arc::new(phoebis_ledger::PriceRevisions::from_yaml(LATE_ROW, "test").unwrap()),
            Arc::new(phoebis_ledger::PlanTables::shipped()),
            &RoutingConfig::default(),
            phoebis_ledger::test_tables::JANUARY_2026,
        );
        assert!(!config.share.listed("claude-late-1", 1_769_903_999_999));
        assert!(config.share.listed("claude-late-1", 1_769_904_000_000));
    }

    /// The start log names the price list's entry in force and its revision count, and a held entry's date only while
    /// one is held, so an operator reads in the log what a restart changes. A lone entry dated after the start is
    /// already in force, so nothing is held.
    #[test]
    fn the_start_log_names_the_price_revisions_and_a_held_entrys_date_only_while_one_is_held() {
        let captured = fake_upstream::Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(captured.clone())
            .finish();
        let held = phoebis_ledger::PriceRevisions::from_yaml(
            &phoebis_ledger::test_tables::API_PRICES
                .replace("effective: 2026-02-01", "effective: 2099-01-01"),
            "test",
        )
        .expect("the list with a held entry parses");
        let alone = phoebis_ledger::PriceRevisions::new(vec![held.in_force(START).clone()], "test")
            .expect("one entry");
        let ahead = phoebis_ledger::PriceRevisions::new(vec![held.latest().clone()], "test")
            .expect("one entry");
        tracing::subscriber::with_default(subscriber, || {
            log_ledger_opened(std::path::Path::new("ledger.sqlite"), &held, START);
            log_ledger_opened(std::path::Path::new("ledger.sqlite"), &alone, START);
            log_ledger_opened(std::path::Path::new("ledger.sqlite"), &ahead, START);
        });
        let text = captured.text();
        assert_eq!(
            text.lines().map(str::trim).collect::<Vec<_>>(),
            [
                "INFO ledger opened ledger=ledger.sqlite pricing=2026-01-01 pricing_revisions=2 \
                 pricing_next=2099-01-01",
                "INFO ledger opened ledger=ledger.sqlite pricing=2026-01-01 pricing_revisions=1",
                "INFO ledger opened ledger=ledger.sqlite pricing=2099-01-01 pricing_revisions=1",
            ]
        );
    }

    /// One row whose `fast` cells differ from its standard ones, so each of the router's two slots shows which cells
    /// it took.
    const FAST_ROW: &str = "\
revisions:
  - effective: 2026-01-01
    models:
      claude-fast-1:
        {input: 2, cache_write_5m: 3, cache_write_1h: 4, cache_read: 1, output: 10,
         fast: {input: 12, cache_write_5m: 15, cache_write_1h: 24, cache_read: 6, output: 60}}
";

    #[test]
    fn the_router_configs_fast_table_reads_a_rows_fast_cells_and_the_dollar_table_its_standard_cells(
    ) {
        let prices = phoebis_ledger::PriceRevisions::from_yaml(FAST_ROW, "test").unwrap();
        let config = router_config(
            Arc::new(prices),
            Arc::new(phoebis_ledger::PlanTables::shipped()),
            &RoutingConfig::default(),
            START,
        );
        let per_token =
            |[input, write_5m, write_1h, read, output]: [f64; 5]| phoebis_routing::Rates {
                input: Some(input / 1_000_000.0),
                cache_read: Some(read / 1_000_000.0),
                write_5m: Some(write_5m / 1_000_000.0),
                write_1h: Some(write_1h / 1_000_000.0),
                output: Some(output / 1_000_000.0),
            };
        assert_eq!(
            config.rates.fast.rates_for("claude-fast-1", 0),
            per_token([12.0, 15.0, 24.0, 6.0, 60.0]),
            "a row with a fast block burns fast at its fast cells"
        );
        assert_eq!(
            config.rates.dollars.rates_for("claude-fast-1", 0),
            per_token([2.0, 3.0, 4.0, 1.0, 10.0]),
            "the dollar table keeps the same row's standard cells"
        );
    }

    #[test]
    fn the_settings_view_says_the_proxy_listener_terminates_tls_when_the_file_names_its_pair() {
        let config = |proxy_lines: &str| -> Config {
            serde_norway::from_str(&format!(
                "admin:\n  listen: 127.0.0.1:8081\n  secret_env: TEST_SETTINGS_ADMIN\n\
                 proxy:\n  listen: 0.0.0.0:8317\n{proxy_lines}\
                 storage:\n  encryption_key_file: storage.key\n  path: router.sqlite\n"
            ))
            .unwrap()
        };
        let plain = settings_view(&config(""), None);
        let paired = settings_view(
            &config("  tls:\n    cert_file: cert.pem\n    key_file: key.pem\n"),
            None,
        );
        assert_eq!((plain.proxy_tls, paired.proxy_tls), (false, true));
    }

    #[test]
    fn the_settings_view_mirrors_the_stats_sections_two_retention_keys() {
        let config: Config = serde_norway::from_str(
            "admin:\n  listen: 127.0.0.1:8081\n  secret_env: TEST_SETTINGS_ADMIN\n\
             proxy:\n  listen: 0.0.0.0:8317\n\
             stats:\n  retention_days: 30\n  rollup_retention_days: 0\n\
             storage:\n  encryption_key_file: storage.key\n  path: router.sqlite\n",
        )
        .unwrap();
        let view = settings_view(&config, None);
        assert_eq!((view.retention_days, view.rollup_retention_days), (30, 0));
    }

    #[tokio::test]
    async fn the_production_resolver_honours_an_explicit_port_and_defaults_to_443() {
        let resolve = resolver_for(&UpstreamConfig::default());
        let addr = |text: &str| text.parse::<std::net::SocketAddr>().unwrap();
        assert_eq!(resolve("127.0.0.1:8317").await, [addr("127.0.0.1:8317")]);
        assert_eq!(resolve("127.0.0.1").await, [addr("127.0.0.1:443")]);
        assert_eq!(resolve("[::1]:8443").await, [addr("[::1]:8443")]);
        assert_eq!(resolve("[::1]").await, [addr("[::1]:443")]);
        let answer = tokio::time::timeout(
            RESOLVE_TIMEOUT + Duration::from_secs(1),
            resolve("no-such-host.invalid"),
        )
        .await
        .expect("the resolver's own bound ends the lookup within RESOLVE_TIMEOUT");
        assert!(answer.is_empty());
    }

    #[test]
    fn the_runtime_teardown_waits_what_the_budget_left_and_the_whole_budget_before_any_shutdown() {
        let deadline = ShutdownDeadline::default();
        let now = std::time::Instant::now();
        assert_eq!(
            deadline.remaining_at(now),
            shutdown_budget(),
            "a start that failed returns before the budget starts"
        );
        deadline.0.set(now + Duration::from_secs(10)).unwrap();
        assert_eq!(
            deadline.remaining_at(now + Duration::from_secs(3)),
            Duration::from_secs(7)
        );
        assert_eq!(
            deadline.remaining_at(now + Duration::from_secs(12)),
            Duration::ZERO,
            "a blocking write past the deadline gets no wait"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn each_shutdown_phase_takes_what_remains_of_one_budget_from_its_start() {
        let start = tokio::time::Instant::now();
        let budget = ShutdownBudget::start(Duration::from_secs(10));
        let phase = |seconds| tokio::time::sleep(Duration::from_secs(seconds));
        assert_eq!(budget.bound("listeners", phase(3)).await, Some(()));
        assert_eq!(budget.remaining(), Duration::from_secs(7));
        assert_eq!(budget.bound("bodies", phase(3)).await, Some(()));
        assert_eq!(budget.remaining(), Duration::from_secs(4));
        assert_eq!(
            budget.bound("catalog", phase(5)).await,
            None,
            "the third phase gets the four seconds the first two left, not a five of its own"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert_eq!(budget.remaining(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shutdown_phase_that_overruns_leaves_the_next_less_down_to_zero() {
        let start = tokio::time::Instant::now();
        let budget = ShutdownBudget::start(Duration::from_secs(10));
        let phase = |seconds| tokio::time::sleep(Duration::from_secs(seconds));
        assert_eq!(budget.bound("listeners", phase(7)).await, Some(()));
        assert_eq!(
            budget.bound("bodies", phase(5)).await,
            None,
            "the overrunning phase is cut where the budget ends"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(10));
        assert_eq!(budget.remaining(), Duration::ZERO);
        assert_eq!(
            budget.bound("catalog", std::future::ready(7)).await,
            Some(7),
            "a phase done at its first poll still answers once nothing remains"
        );
        assert_eq!(
            budget.bound("ledger", phase(1)).await,
            None,
            "a phase still pending gets nothing once the budget is spent"
        );
        assert_eq!(
            start.elapsed(),
            Duration::from_secs(10),
            "a spent budget waits for nothing"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_capped_phase_ends_at_its_cap_and_leaves_the_phases_after_it_the_rest_of_the_budget()
    {
        let start = tokio::time::Instant::now();
        let budget = ShutdownBudget::start(Duration::from_secs(35));
        let phase = |seconds| tokio::time::sleep(Duration::from_secs(seconds));
        assert_eq!(
            budget
                .bound_within("listeners", Duration::from_secs(30), phase(60))
                .await,
            None,
            "a stream that outlives the drain is cut at the cap"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(30));
        assert_eq!(budget.remaining(), Duration::from_secs(5));
        assert_eq!(
            budget.bound("ledger", phase(4)).await,
            Some(()),
            "the phases after it share what the cap left"
        );
        assert_eq!(
            budget
                .bound_within("router", Duration::from_secs(30), phase(2))
                .await,
            None,
            "a cap past the deadline is cut to it"
        );
        assert_eq!(start.elapsed(), Duration::from_secs(35));
    }
}
