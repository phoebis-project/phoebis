mod common;

use fake_upstream::{FakeUpstream, Respond, Rule};
use phoebis_oauth::{
    control_request, exchange_body, parse_token_response, refresh_body, AcquireError, ControlKind,
    CredentialManager,
};
use phoebis_profile::{
    claude_code_2_1_352_linux_x64,
    fixtures::{control_head, control_response, ControlFixture},
};
use phoebis_store::{
    AccountKind, AccountRow, AccountState, NewBundle, OutcomeWord, RefreshAttempt, Secret,
    StateCause, StorageKey, Store,
};
use phoebis_transport::{
    connector_builder,
    control::{resolving_to, ControlClient, ResolveFuture, Resolver},
    request::{write_request, RawRequest},
    Plane,
};
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc,
};

fn refresh_body_matches_measured_key_order() {
    let p = claude_code_2_1_352_linux_x64();
    let b = refresh_body(p, "sk-ant-ort01-PLACEHOLDER", "user:profile user:inference");
    assert_eq!(
        String::from_utf8(b).unwrap(),
        r#"{"grant_type":"refresh_token","refresh_token":"sk-ant-ort01-PLACEHOLDER","client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","scope":"user:profile user:inference"}"#
    );
}

async fn wire_of(req: &RawRequest) -> Vec<u8> {
    let mut wire = Vec::new();
    write_request(&mut wire, req, None)
        .await
        .expect("a Vec takes the whole request");
    wire
}

#[tokio::test]
async fn control_requests_serialize_to_the_fixture_heads() {
    refresh_body_matches_measured_key_order();
    let p = claude_code_2_1_352_linux_x64();
    let fixture = control_head(ControlFixture::Roles);
    let req = control_request(
        p,
        ControlKind::Roles,
        Some("sk-ant-oat01-PLACEHOLDER"),
        None,
    );
    assert_eq!(wire_of(&req).await, fixture);
    let usage = control_request(
        p,
        ControlKind::Usage,
        Some("sk-ant-oat01-PLACEHOLDER"),
        None,
    );
    assert_eq!(wire_of(&usage).await, control_head(ControlFixture::Usage));
    let raw = control_head(ControlFixture::Token);
    let terminator = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let token = control_request(
        p,
        ControlKind::Token,
        None,
        Some(raw[terminator..].to_vec()),
    );
    assert_eq!(wire_of(&token).await, raw);
    let profile = control_request(
        p,
        ControlKind::Profile,
        Some("sk-ant-oat01-PLACEHOLDER"),
        None,
    );
    assert_eq!(
        wire_of(&profile).await,
        control_head(ControlFixture::Profile)
    );
    let t = parse_token_response(control_response(ControlFixture::Token)).unwrap();
    assert_eq!(t.expires_in, 28800);
    assert_eq!(
        t.account.unwrap().uuid,
        "00000000-0000-4000-8000-000000000001"
    );
}

#[test]
fn the_code_grant_body_matches_the_captured_fixture() {
    let p = claude_code_2_1_352_linux_x64();
    let raw = control_head(ControlFixture::TokenCode);
    let terminator = raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    let captured = &raw[terminator..];
    let fields: serde_json::Map<String, serde_json::Value> =
        serde_json::from_slice(captured).unwrap();
    let field = |key: &str| fields[key].as_str().unwrap();
    let body = exchange_body(
        p,
        field("code"),
        field("redirect_uri"),
        field("code_verifier"),
        field("state"),
    );
    assert_eq!(
        String::from_utf8(body).unwrap(),
        std::str::from_utf8(captured).unwrap()
    );
}

fn store_with_account(store: Store) -> Arc<Store> {
    let store = Arc::new(store);
    store
        .insert_account(&AccountRow {
            identity: Some(phoebis_store::Identity {
                account_uuid: "00000000-0000-4000-8000-000000000001".into(),
                email: "test@example.invalid".into(),
                organization_uuid: None,
            }),
            ..AccountRow::for_tests("a", AccountKind::Oauth)
        })
        .unwrap();
    store
}

async fn manager_with(
    rules: Vec<Rule>,
    now: Arc<AtomicI64>,
) -> (CredentialManager, Arc<Store>, FakeUpstream) {
    let store = Store::open_in_memory(&StorageKey::generate(), common::wall()).unwrap();
    manager_with_store(rules, now, store).await
}

/// A manager on the clock `now` over `store` with account `a` added, its control client resolving to a fake upstream on
/// `rules` and trusting its CA.
async fn manager_with_store(
    rules: Vec<Rule>,
    now: Arc<AtomicI64>,
    store: Store,
) -> (CredentialManager, Arc<Store>, FakeUpstream) {
    let up = FakeUpstream::start(rules).await;
    let store = store_with_account(store);
    (manager_over(store.clone(), &up, now), store, up)
}

/// A manager over a store that already holds its accounts. A second one over the same store stands for a restart.
fn manager_over(store: Arc<Store>, up: &FakeUpstream, now: Arc<AtomicI64>) -> CredentialManager {
    let p = claude_code_2_1_352_linux_x64();
    let mut b = connector_builder(p, Plane::Control).unwrap();
    phoebis_transport::trust_extra_ca(&mut b, up.ca_pem()).unwrap();
    let control = Arc::new(ControlClient::new(b.build(), resolving_to(up.addr())));
    let clock: phoebis_oauth::Clock = Arc::new(move || now.load(Ordering::SeqCst));
    CredentialManager::new(store, control, p, clock)
}

/// `manager_with_store` over a store on the file at `path`, for a case that writes a row through a raw connection.
async fn manager_on_file(
    rules: Vec<Rule>,
    now: Arc<AtomicI64>,
    path: &std::path::Path,
) -> (CredentialManager, Arc<Store>, FakeUpstream) {
    let store = Store::open(path, &StorageKey::generate(), common::wall()).unwrap();
    manager_with_store(rules, now, store).await
}

/// Opens the account's refresh attempt through the store's one read, as the refresh job does, and answers its id.
fn open_attempt(store: &Store, account_id: &str) -> u64 {
    let read = store.read_for_refresh(account_id, true, |_| true, |_| true);
    match read
        .map_err(|failure| failure.error)
        .expect("the store reads the account")
        .map(|read| read.attempt)
    {
        Some(RefreshAttempt::Opened(id)) => id,
        _ => panic!("no refresh attempt opened for {account_id}"),
    }
}

#[tokio::test]
async fn concurrent_acquires_coalesce_into_one_refresh() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let token_rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: control_response(ControlFixture::Token).to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![token_rule], now.clone()).await;
    // Expired token: expires_at in the past forces a refresh on first acquire.
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let mgr = Arc::new(mgr);
    let results = futures::future::join_all((0..8).map(|_| {
        let m = mgr.clone();
        async move { m.acquire("a").await }
    }))
    .await;
    for r in results {
        assert_eq!(r.unwrap().secret.expose(), "sk-ant-oat01-PLACEHOLDER");
    }
    assert_eq!(
        up.requests()
            .iter()
            .filter(|r| r.line.starts_with("POST /v1/oauth/token"))
            .count(),
        1,
        "one refresh for eight callers"
    );
    let stored = store.credentials("a").unwrap().unwrap();
    assert_eq!(stored.issued_at, 1_000_000);
    assert_eq!(stored.expires_at, 1_000_000 + 28_800_000);
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    up.shutdown().await;
}

/// A bundle paired under an older build asks for the scopes it was granted, since the pinned build's wider list
/// would ask for a scope that grant never held. The pinned list serves a bundle that stored none.
#[tokio::test]
async fn a_bundle_with_stored_scopes_refreshes_with_them() {
    const OLDER_BUILD: &str =
        "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
    const PINNED_FALLBACK: &str = "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload user:plugins";
    for (stored, granted) in [(OLDER_BUILD, OLDER_BUILD), ("", PINNED_FALLBACK)] {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let token_rule = Rule {
            path_prefix: "/v1/oauth/token".into(),
            respond: Respond::Json {
                status: 200,
                headers: vec![],
                body: control_response(ControlFixture::Token).to_vec(),
            },
        };
        let (mgr, store, up) = manager_with(vec![token_rule], now).await;
        store
            .commit_credentials(
                "a",
                1,
                1,
                None,
                None,
                &NewBundle {
                    access_token: Secret::new("old"),
                    refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                    issued_at: 0,
                    expires_at: 1,
                    refresh_expires_at: None,
                    scopes: stored.into(),
                },
            )
            .unwrap();
        mgr.acquire("a").await.unwrap();
        let requests = up.requests();
        let grant = requests
            .iter()
            .find(|r| r.line.starts_with("POST /v1/oauth/token"))
            .expect("the expired bundle sends one refresh grant");
        let body: serde_json::Value = serde_json::from_slice(&grant.body).unwrap();
        assert_eq!(body["scope"], granted, "stored scopes {stored:?}");
        up.shutdown().await;
    }
}

/// An expired bundle at generation 1 under `a`, and a manager whose token endpoint answers the fixture, so the first
/// acquisition refreshes it to generation 2.
async fn refreshed_once() -> (CredentialManager, Arc<Store>, FakeUpstream, AccountRow) {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let token_rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: control_response(ControlFixture::Token).to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![token_rule], now).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    let token = mgr.acquire_for(&row, Some(1)).await.unwrap();
    assert_eq!(
        (token.secret.expose(), token.generation),
        ("sk-ant-oat01-PLACEHOLDER", 2)
    );
    (mgr, store, up, row)
}

#[tokio::test]
async fn a_refresh_commit_replaces_the_cached_bundle_so_the_next_acquisition_reads_no_store() {
    let (mgr, store, up, row) = refreshed_once().await;
    let before = store.debug_lock_count();
    let token = mgr.acquire_for(&row, Some(2)).await.unwrap();
    assert_eq!(
        (token.secret.expose(), token.generation),
        ("sk-ant-oat01-PLACEHOLDER", 2)
    );
    assert_eq!(store.debug_lock_count(), before, "no store read");
    up.shutdown().await;
}

#[tokio::test]
async fn a_refreshed_bundle_serves_an_older_expectation_without_a_store_read() {
    let (mgr, store, up, row) = refreshed_once().await;
    let before = store.debug_lock_count();
    // The router's snapshot still names the generation it loaded before the refresh committed.
    let token = mgr.acquire_for(&row, Some(1)).await.unwrap();
    assert_eq!(
        (token.secret.expose(), token.generation),
        ("sk-ant-oat01-PLACEHOLDER", 2)
    );
    assert_eq!(store.debug_lock_count(), before, "no store read");
    up.shutdown().await;
}

#[tokio::test]
async fn a_reconnected_slot_answers_its_new_bundle_under_the_restarted_generation() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    let bundle = |token: &str| NewBundle {
        access_token: Secret::new(token),
        refresh_token: Some(Secret::new("rt")),
        issued_at: 1_000_000,
        expires_at: 1_000_000 + 3_600_000,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    };
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("before"))
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    let token = mgr.acquire_for(&row, Some(1)).await.unwrap();
    assert_eq!((token.secret.expose(), token.generation), ("before", 1));
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    store
        .commit_credentials("a", 1, lifecycle, None, None, &bundle("after"))
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    let token = mgr.acquire_for(&row, Some(1)).await.unwrap();
    assert_eq!(
        (token.secret.expose(), token.generation),
        ("after", 1),
        "the generation restarted under the new lifecycle, so the old bundle's figure matches it"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_dead_refresh_token_marks_reauth_required_and_stops_retrying() {
    for (status, body) in [
        (
            400,
            r#"{"error":"invalid_grant","error_description":"revoked"}"#,
        ),
        (401, ""),
    ] {
        let now = Arc::new(AtomicI64::new(1_000_000));
        let rule = Rule {
            path_prefix: "/v1/oauth/token".into(),
            respond: Respond::Json {
                status,
                headers: vec![],
                body: body.into(),
            },
        };
        let (mgr, store, up) = manager_with(vec![rule], now).await;
        store
            .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
            .unwrap();
        for _ in 0..2 {
            let answer = mgr.acquire("a").await;
            assert!(
                matches!(answer, Err(AcquireError::ReauthRequired(..))),
                "behind a {status}: {answer:?}"
            );
        }
        assert_eq!(
            up.requests().len(),
            1,
            "no retry after a {status} that ends the refresh token"
        );
        assert_eq!(
            store.account("a").unwrap().unwrap().state,
            AccountState::ReauthRequired,
            "behind a {status}"
        );
        up.shutdown().await;
    }
}

#[tokio::test]
async fn a_marked_account_with_a_new_bundle_is_acquired_once_it_is_invalidated() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    let marked = store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap()
        .generation;
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::ReauthRequired(Some(_)))
    ));

    // The operator pairs the slot again without a disconnect, so the new bundle stands under the refused sign-in.
    store
        .commit_pairing("a", 1, 1, Some(marked), &bundle_past_the_margin("paired"))
        .unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Paired)
        .unwrap();
    mgr.invalidate("a");
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "paired");
    up.shutdown().await;
}

#[tokio::test]
async fn a_definitive_refresh_failure_and_the_quarantine_store_refresh_failed() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1))
        .unwrap();
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::ReauthRequired(..))
    ));
    let row = store.account("a").unwrap().unwrap();
    assert_eq!(
        (row.state, row.state_cause),
        (AccountState::ReauthRequired, StateCause::RefreshFailed)
    );
    up.shutdown().await;

    // A refresh still open at a start quarantines its account under the same word.
    let (mgr, store, up) = manager_with(vec![], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(2_000_000))
        .unwrap();
    open_attempt(&store, "a");
    assert_eq!(mgr.recover_on_start().unwrap(), vec!["a".to_string()]);
    let row = store.account("a").unwrap().unwrap();
    assert_eq!(
        (row.state, row.state_cause),
        (AccountState::ReauthRequired, StateCause::RefreshFailed)
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_repeated_backoff_failure_leaves_the_credentials_last_error_row_untouched() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    };
    // The store stamps the row on a clock of its own, apart from the manager's, so a step of it moves the stamp a
    // write would leave without moving the manager past its backoff.
    let stamped = Arc::new(AtomicI64::new(1_000_000));
    let at = stamped.clone();
    let (mgr, store, up) = manager_with_store(
        vec![rule],
        now.clone(),
        Store::open_in_memory(
            &StorageKey::generate(),
            Arc::new(move || at.load(Ordering::SeqCst)),
        )
        .unwrap(),
    )
    .await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();

    assert!(mgr.acquire("a").await.is_err());
    let after_first = store.credential_metadata("a").unwrap().unwrap();
    assert_eq!(
        after_first.last_error.as_deref(),
        Some("refresh rejected with status 503")
    );

    stamped.fetch_add(1, Ordering::SeqCst);
    // The 503 armed a backoff the manager's own clock never moves past, so every later acquire fails
    // on the backoff itself rather than reaching the token endpoint again.
    assert!(mgr.acquire("a").await.is_err());
    let after_second = store.credential_metadata("a").unwrap().unwrap();
    assert_eq!(
        after_second.last_error.as_deref(),
        Some("refresh is waiting out a backoff")
    );
    assert_ne!(
        after_second.last_error_at, after_first.last_error_at,
        "a message that changed from the row's still writes"
    );

    stamped.fetch_add(1, Ordering::SeqCst);
    assert!(mgr.acquire("a").await.is_err());
    let after_third = store.credential_metadata("a").unwrap().unwrap();
    assert_eq!(
        after_third.last_error_at, after_second.last_error_at,
        "the same message a second time leaves the row untouched"
    );

    up.shutdown().await;
}

/// `acquire_for` records the failure from a blocking thread, a path of its own beside `acquire`'s inline write.
#[tokio::test]
async fn a_backoff_through_acquire_for_shows_up_as_the_credentials_last_error() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let row = store.account("a").unwrap().unwrap();

    assert!(mgr.acquire_for(&row, None).await.is_err());
    // The 503 armed a backoff the manager's clock never moves past, so this acquire opens no attempt.
    assert!(mgr.acquire_for(&row, None).await.is_err());
    assert_eq!(
        store
            .credential_metadata("a")
            .unwrap()
            .unwrap()
            .last_error
            .as_deref(),
        Some("refresh is waiting out a backoff")
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_acquisition_inside_a_backoff_answers_the_stored_token_while_another_writer_holds_the_registry(
) {
    let now = Arc::new(AtomicI64::new(1_120_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let (mgr, store, up) = manager_on_file(vec![rule], now, &path).await;
    // 80 s left of a 400 s lifetime: inside the margin, so each acquisition takes the refresh path while the stored
    // token still works.
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
        .unwrap();
    // The 503 arms a backoff of a minute that the manager's clock never moves past.
    mgr.acquire("a").await.unwrap();

    // Another process holds the registry's write lock through the second acquisition.
    let mut raw = rusqlite::Connection::open(&path).unwrap();
    let held = raw
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "old");
    drop(held);
    up.shutdown().await;
}

/// The upstream's code holds 3 times `a`, a line feed and 66 times `b`. The stored text drops the line feed and
/// keeps the first 64 bytes, 3 times `a` and 61 times `b`.
#[tokio::test]
async fn a_refused_refreshs_code_past_the_bound_is_stored_cut_and_printable() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"aaa\nbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}"#.to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1))
        .unwrap();

    assert!(mgr.acquire("a").await.is_err());
    let metadata = store.credential_metadata("a").unwrap().unwrap();
    assert_eq!(
        metadata.last_error.as_deref(),
        Some("refresh rejected with status 400 (aaabbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb)")
    );
    up.shutdown().await;
}

fn token_answer() -> Respond {
    Respond::Json {
        status: 200,
        headers: vec![],
        body: control_response(ControlFixture::Token).to_vec(),
    }
}

/// Issued at `800_000`, early enough that a refresh at `1_120_000` runs inside the margin of either expiry the
/// floor tests use.
fn old_bundle(expires_at: i64) -> NewBundle {
    NewBundle {
        access_token: Secret::new("old"),
        refresh_token: Some(Secret::new("rt")),
        issued_at: 800_000,
        expires_at,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    }
}

fn token_posts(up: &FakeUpstream) -> usize {
    up.requests()
        .iter()
        .filter(|r| r.line.starts_with("POST /v1/oauth/token"))
        .count()
}

#[tokio::test]
async fn a_lost_response_keeps_the_old_token_through_the_floor_and_retries_once_past_it() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::CloseAfterRequest,
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    // 80 s left of a 400 s lifetime: inside the 100 s margin but still valid, so the refresh runs while the token is usable.
    now.store(1_120_000, Ordering::SeqCst);
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
        .unwrap();
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "old",
        "an uncertain rotation does not cost a usable token"
    );
    assert_eq!(store.pending_refresh_attempts().unwrap().len(), 1);
    let attempt = store.last_refresh_attempt("a", 1).unwrap().unwrap();
    assert_eq!(attempt.outcome, Some(OutcomeWord::Uncertain));
    assert!(
        attempt.detail.is_some_and(|detail| !detail.is_empty()),
        "an uncertain attempt says what went uncertain, or the operator has nothing to act on"
    );
    now.store(1_150_000, Ordering::SeqCst);
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "old");
    assert_eq!(up.requests().len(), 1, "the floor spaces the retry");
    up.set_rule_after(1, "/v1/oauth/token", token_answer());
    now.store(1_185_000, Ordering::SeqCst);
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "sk-ant-oat01-PLACEHOLDER",
        "past the floor one retry runs with the stored refresh token"
    );
    assert_eq!(up.requests().len(), 2);
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "the commit settled the uncertain attempt"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_second_lost_response_leaves_the_attempt_open_and_a_restart_retries_it() {
    let now = Arc::new(AtomicI64::new(1_120_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::CloseAfterRequest,
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
        .unwrap();
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "old");
    now.store(1_185_000, Ordering::SeqCst);
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "old");
    assert_eq!(up.requests().len(), 2, "the retry past the floor ran");
    assert_eq!(
        store.pending_refresh_attempts().unwrap().len(),
        2,
        "the retry's own uncertain outcome sits beside the first"
    );
    // Past the token's expiry and inside the floor the second lost answer armed.
    now.store(1_220_000, Ordering::SeqCst);
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::Quarantined)
    ));
    assert_eq!(up.requests().len(), 2);

    drop(mgr);
    let restarted = manager_over(store.clone(), &up, now);
    assert_eq!(restarted.recover_on_start().unwrap(), Vec::<String>::new());
    assert_eq!(
        store.account("a").unwrap().unwrap().state,
        AccountState::Ready
    );
    up.set_rule_after(2, "/v1/oauth/token", token_answer());
    assert_eq!(
        restarted.acquire("a").await.unwrap().secret.expose(),
        "sk-ant-oat01-PLACEHOLDER"
    );
    let requests = up.requests();
    assert_eq!(requests.len(), 3);
    let body: serde_json::Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(body["refresh_token"], "rt");
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    up.shutdown().await;
}

#[tokio::test]
async fn an_unreadable_200_quarantines_inside_the_floor_and_retries_once_past_it() {
    let now = Arc::new(AtomicI64::new(1_120_000));
    // `access_token` and `expires_in` are required, so this 200 cannot be read.
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_150_000))
        .unwrap();
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "old");
    let attempt = store.last_refresh_attempt("a", 1).unwrap().unwrap();
    assert_eq!(
        (attempt.outcome, attempt.detail.as_deref()),
        (
            Some(OutcomeWord::Uncertain),
            Some("refresh response could not be read")
        )
    );
    now.store(1_160_000, Ordering::SeqCst);
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::Quarantined)
    ));
    assert_eq!(up.requests().len(), 1, "the floor spaces the retry");
    up.set_rule_after(1, "/v1/oauth/token", token_answer());
    now.store(1_185_000, Ordering::SeqCst);
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "sk-ant-oat01-PLACEHOLDER"
    );
    assert_eq!(up.requests().len(), 2);
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    up.shutdown().await;
}

#[tokio::test]
async fn a_failed_credential_commit_quarantines_inside_the_floor_and_retries_once_past_it() {
    let now = Arc::new(AtomicI64::new(1_120_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: token_answer(),
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_150_000))
        .unwrap();
    store.debug_fail_next_credential_commit();
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "old");
    let attempt = store.last_refresh_attempt("a", 1).unwrap().unwrap();
    assert_eq!(attempt.outcome, Some(OutcomeWord::Uncertain));
    assert!(attempt
        .detail
        .as_deref()
        .is_some_and(|detail| detail.starts_with("commit failed after a rotated response")));
    now.store(1_160_000, Ordering::SeqCst);
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::Quarantined)
    ));
    assert_eq!(token_posts(&up), 1, "the floor spaces the retry");
    now.store(1_185_000, Ordering::SeqCst);
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "sk-ant-oat01-PLACEHOLDER"
    );
    assert_eq!(token_posts(&up), 2);
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    let settled = store.refresh_attempts_resolved_after(0, 0, 10).unwrap();
    assert_eq!(
        settled
            .iter()
            .map(|a| (a.outcome.as_str(), a.detail.as_deref()))
            .collect::<Vec<_>>(),
        [("failed", Some("superseded")), ("committed", None)],
        "the retry's commit settled the uncertain attempt"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refreshed_bundle_with_a_foreign_account_uuid_is_rejected() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let foreign = String::from_utf8(control_response(ControlFixture::Token).to_vec())
        .unwrap()
        .replace(
            "00000000-0000-4000-8000-000000000001",
            "00000000-0000-4000-8000-0000000000ff",
        );
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: foreign.into_bytes(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::ReauthRequired(..))
    ));
    assert_eq!(
        store
            .credentials("a")
            .unwrap()
            .unwrap()
            .access_token
            .expose(),
        "old",
        "the foreign bundle is never committed"
    );
    assert!(matches!(
        store.account("a").unwrap().unwrap().state,
        AccountState::ReauthRequired
    ));
    up.shutdown().await;
}

#[tokio::test]
async fn a_short_lived_token_is_not_permanently_inside_its_own_margin() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    // 400 s of lifetime with 200 s left: a flat five-minute margin would refresh this on every single call.
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("short"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 800_000,
                expires_at: 1_200_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    assert_eq!(mgr.acquire("a").await.unwrap().secret.expose(), "short");
    assert!(
        up.requests().is_empty(),
        "the margin is (expires_at - issued_at) / 4, so 100 s here"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn refresh_now_serves_the_stored_token_when_the_generation_already_moved() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    let stale = store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("rejected"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 1_000_000,
                expires_at: 1_000_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap()
        .generation;
    store
        .commit_credentials(
            "a",
            1,
            1,
            Some(stale),
            None,
            &NewBundle {
                access_token: Secret::new("fresh"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 1_000_000,
                expires_at: 1_000_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    // The 401 that triggered this carried the rejected generation, which another caller has already replaced.
    let row = store.account("a").unwrap().unwrap();
    assert_eq!(
        mgr.refresh_now(&row, stale).await.unwrap().secret.expose(),
        "fresh"
    );
    assert!(up.requests().is_empty());
    up.shutdown().await;
}

#[tokio::test]
async fn refresh_now_for_a_row_of_an_earlier_sign_in_rotates_nothing() {
    // The call went out under the first sign-in's token at generation 2.
    let (mgr, store, up, held) = refreshed_once().await;
    // The account signs in again, and the new sign-in's token count starts at 1.
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    store
        .commit_credentials(
            "a",
            1,
            lifecycle,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("again"),
                refresh_token: Some(Secret::new("rt-again")),
                issued_at: 1_000_000,
                expires_at: 1_000_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let answer = mgr.refresh_now(&held, 2).await;
    assert_eq!(
        token_posts(&up),
        1,
        "the first sign-in's refresh is the one token request, so the new sign-in's refresh token is not spent"
    );
    assert!(matches!(answer, Err(AcquireError::Stale)), "{answer:?}");
    assert_eq!(
        store.credentials("a").unwrap().unwrap().generation,
        1,
        "the new sign-in's token is not rotated"
    );
    up.shutdown().await;
}

/// A manager whose resolver never yields an address, so every refresh fails before a byte is written.
async fn manager_without_upstream(now: Arc<AtomicI64>) -> (CredentialManager, Arc<Store>) {
    let p = claude_code_2_1_352_linux_x64();
    let resolver: Resolver = Arc::new(|_| Box::pin(async { Vec::new() }) as ResolveFuture);
    let control = Arc::new(ControlClient::new(
        connector_builder(p, Plane::Control).unwrap().build(),
        resolver,
    ));
    let store =
        store_with_account(Store::open_in_memory(&StorageKey::generate(), common::wall()).unwrap());
    let n = now.clone();
    let clock: phoebis_oauth::Clock = Arc::new(move || n.load(Ordering::SeqCst));
    (
        CredentialManager::new(store.clone(), control, p, clock),
        store,
    )
}

#[tokio::test]
async fn an_unreachable_upstream_does_not_quarantine() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store) = manager_without_upstream(now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::Unavailable(_))
    ));
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "a request that never left resolves its attempt instead of quarantining the account"
    );

    now.store(1_004_000, Ordering::SeqCst);
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::Unavailable(_))
    ));
    assert_eq!(
        store
            .refresh_attempts_resolved_after(0, 0, 10)
            .unwrap()
            .len(),
        1,
        "a call inside the backoff of a transport failure opens no attempt of its own"
    );

    // Past the backoff the first failure armed, with 100 ms left of a 210 s lifetime, so the refresh runs
    // again and still cannot reach anything. The bundle is committed from outside the manager, which drops the
    // cached one as a pairing confirm does, or the call would answer the newer generation without a refresh.
    now.store(1_010_000, Ordering::SeqCst);
    store
        .commit_credentials(
            "a",
            1,
            1,
            Some(1),
            None,
            &NewBundle {
                access_token: Secret::new("still-good"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 800_000,
                expires_at: 1_010_100,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    mgr.invalidate("a");
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "still-good"
    );
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    assert_eq!(
        store.refresh_attempts_resolved_after(0, 0, 10).unwrap().len(),
        2,
        "the last call read the committed bundle and opened a refresh of its own, rather than answering the \
         stored generation as a refresh that moved past the cached one"
    );
}

#[tokio::test]
async fn a_panicking_refresh_does_not_poison_the_account() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let token_rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: control_response(ControlFixture::Token).to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![token_rule], now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    mgr.debug_panic_on_next_refresh();
    assert!(mgr.acquire("a").await.is_err());
    assert!(
        up.requests().is_empty(),
        "the panicking refresh never reached the upstream"
    );
    // The in-flight entry is gone, so this starts a refresh of its own instead of joining the dead future.
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "sk-ant-oat01-PLACEHOLDER"
    );
    assert_eq!(up.requests().len(), 1);
    up.shutdown().await;
}

#[tokio::test]
async fn the_token_endpoint_is_asked_again_only_once_the_wait_behind_its_answer_ends() {
    for (status, retry_after, last_quiet_second) in
        [(502, "5", 59), (429, "120", 119), (429, "86400", 899)]
    {
        let now = Arc::new(AtomicI64::new(1_120_000));
        let rule = Rule {
            path_prefix: "/v1/oauth/token".into(),
            respond: Respond::Json {
                status,
                headers: vec![("Retry-After".into(), retry_after.into())],
                body: b"{}".to_vec(),
            },
        };
        let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
        // 80 s left of a 400 s lifetime: inside the 100 s margin, so each acquire below drives the refresh path. The
        // token ends inside the longer waits, so the rows count the requests and read no answer.
        store
            .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
            .unwrap();
        let _ = mgr.acquire("a").await;
        assert_eq!(token_posts(&up), 1);
        assert!(
            store.pending_refresh_attempts().unwrap().is_empty(),
            "a {status} fails its attempt rather than quarantining the account"
        );

        now.fetch_add(last_quiet_second * 1_000, Ordering::SeqCst);
        let _ = mgr.acquire("a").await;
        assert_eq!(
            token_posts(&up),
            1,
            "{last_quiet_second} s behind a {status} with a Retry-After of {retry_after}"
        );

        now.fetch_add(1_000, Ordering::SeqCst);
        let _ = mgr.acquire("a").await;
        assert_eq!(
            token_posts(&up),
            2,
            "one second later, behind a {status} with a Retry-After of {retry_after}"
        );
        up.shutdown().await;
    }
}

#[tokio::test]
async fn a_refresh_still_running_at_shutdown_is_drained_and_commits_with_no_pending_row() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::Json {
            status: 200,
            headers: vec![],
            body: control_response(ControlFixture::Token).to_vec(),
        })),
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let mgr = Arc::new(mgr);
    // The caller goes away with the token request in flight, as a usage poll or a catalog retry does when the
    // process winds down; the refresh itself runs on.
    let caller = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (!up.requests().is_empty()).then_some(())
    })
    .await;
    caller.abort();
    let drain = mgr.drain_within(std::time::Duration::from_secs(60));
    tokio::join!(drain, async { up.release() });
    assert_eq!(
        store
            .credentials("a")
            .unwrap()
            .unwrap()
            .access_token
            .expose(),
        "sk-ant-oat01-PLACEHOLDER",
        "the rotated token is stored before the drain returns"
    );
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "the attempt resolved, so the next start finds nothing to quarantine"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_requested_after_the_drain_began_starts_nothing_and_is_refused() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 200,
            headers: vec![],
            body: control_response(ControlFixture::Token).to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    mgr.drain_within(std::time::Duration::from_secs(60)).await;
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::ShuttingDown)
    ));
    assert!(up.requests().is_empty(), "no token request went out");
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    assert!(
        store
            .credential_metadata("a")
            .unwrap()
            .unwrap()
            .last_error
            .is_none(),
        "a shutdown says nothing about the account, so nothing outlives the process"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_forced_refresh_asked_after_the_drain_began_is_refused_at_once() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    mgr.drain_within(std::time::Duration::from_secs(60)).await;
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), mgr.refresh_now(&row, 1))
        .await
        .expect("the call ended inside its bound");
    assert!(
        matches!(answer, Err(AcquireError::ShuttingDown)),
        "{answer:?}"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_late_invalid_grant_leaves_the_re_paired_slot_alone() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        })),
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let mgr = Arc::new(mgr);
    let refreshing = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    while up.requests().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }

    // The operator disconnects and pairs the slot again while the token request is still in flight.
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    store
        .commit_credentials(
            "a",
            1,
            lifecycle,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("fresh"),
                refresh_token: Some(Secret::new("rt2")),
                issued_at: 1_000_000,
                expires_at: 1_000_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    up.release();
    assert!(matches!(
        refreshing.await.unwrap(),
        Err(AcquireError::ReauthRequired(..))
    ));

    assert!(
        matches!(
            store.account("a").unwrap().unwrap().state,
            AccountState::Ready
        ),
        "the verdict was about credentials the disconnect already threw away"
    );
    assert_eq!(
        store
            .credentials("a")
            .unwrap()
            .unwrap()
            .access_token
            .expose(),
        "fresh"
    );
    let attempt = store.last_refresh_attempt("a", 1).unwrap().unwrap();
    assert_eq!(
        attempt.detail.as_deref(),
        Some("disconnected"),
        "the disconnect settled the attempt, and the late verdict does not rewrite it"
    );
    up.shutdown().await;
}

/// The token endpoint refusing each refresh token for good, each post held until the case releases the gate.
fn refusing_until_released() -> Rule {
    Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        })),
    }
}

/// `old_bundle` issued at 0 and past its expiry, so an acquisition refreshes it, under its own refresh token.
fn expired_bundle(refresh_token: &str) -> NewBundle {
    NewBundle {
        refresh_token: Some(Secret::new(refresh_token)),
        issued_at: 0,
        ..old_bundle(1)
    }
}

/// Signs account `a` in again as an operator does, through a disconnect and a pairing under the next lifecycle, with
/// an expired bundle under `refresh_token`, and answers the new sign-in's row.
fn sign_in_again(store: &Store, refresh_token: &str) -> AccountRow {
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    store
        .commit_credentials(
            "a",
            1,
            lifecycle,
            None,
            None,
            &expired_bundle(refresh_token),
        )
        .unwrap();
    store.account("a").unwrap().unwrap()
}

/// Returns once each task of the case is parked with no blocking read in flight, the one state in which a paused clock
/// moves on. A call spawned ahead of it is then parked on the refresh it joined, since the gate holds that refresh's
/// post and each read ahead of the join ends by itself. The clock runs again before the case releases the gate, since a
/// paused one would lapse the timeout of a post whose bytes are still crossing the socket.
async fn settled() {
    tokio::time::pause();
    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    tokio::time::resume();
}

#[tokio::test]
async fn a_forced_refresh_that_joined_another_sign_ins_refused_refresh_takes_its_own() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![refusing_until_released()], now).await;
    up.set_rule_after(1, "/v1/oauth/token", token_answer());
    store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap();
    let first = store.account("a").unwrap().unwrap();
    let mgr = Arc::new(mgr);
    tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.refresh_now(&first, 1).await }
    });
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (token_posts(&up) == 1).then_some(())
    })
    .await;
    let second = sign_in_again(&store, "rt2");
    let joined = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.refresh_now(&second, 1).await }
    });
    settled().await;
    up.release();
    let token = joined.await.unwrap().unwrap();
    assert_eq!(
        (token.sign_in, token.secret.expose()),
        ((1, 2), "sk-ant-oat01-PLACEHOLDER")
    );
    assert_eq!(
        token_posts(&up),
        2,
        "the second sign-in's refresh is a token request of its own"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_acquisition_that_joined_another_sign_ins_refused_refresh_takes_its_own() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![refusing_until_released()], now).await;
    up.set_rule_after(1, "/v1/oauth/token", token_answer());
    store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap();
    let mgr = Arc::new(mgr);
    // An acquisition's refresh holds no sign-in, so its failure names the sign-in of the row it read.
    tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (token_posts(&up) == 1).then_some(())
    })
    .await;
    let second = sign_in_again(&store, "rt2");
    let joined = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire_for(&second, None).await }
    });
    settled().await;
    up.release();
    let token = joined.await.unwrap().unwrap();
    assert_eq!(
        (token.sign_in, token.secret.expose()),
        ((1, 2), "sk-ant-oat01-PLACEHOLDER")
    );
    assert_eq!(
        token_posts(&up),
        2,
        "the second sign-in's refresh is a token request of its own"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_acquisition_of_an_earlier_sign_in_hands_on_the_mark_that_its_first_refresh_landed() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    store
        .commit_credentials(
            "a",
            1,
            lifecycle,
            None,
            None,
            &bundle_past_the_margin("second"),
        )
        .unwrap();
    let second = store.account("a").unwrap().unwrap();
    // Cached with no refresh, since a read of the stored bundle of the third sign-in would answer the call `Stale`
    // ahead of its refresh.
    mgr.acquire_for(&second, None).await.unwrap();
    // No invalidate follows, as for a caller whose cache hit came ahead of the pairing's invalidate. The third
    // sign-in's bundle stands at the cached one's credential generation, so the call's refresh goes on to the token
    // endpoint.
    sign_in_again(&store, "rt3");
    now.store(4_540_000, Ordering::SeqCst);
    let answer = mgr.acquire_for(&second, None).await;
    let Err(AcquireError::ReauthRequired(Some(mark))) = &answer else {
        panic!("{answer:?}");
    };
    assert_eq!((mark.incarnation, mark.lifecycle_generation), (1, 3));
    up.shutdown().await;
}

#[tokio::test]
async fn an_acquisition_of_an_earlier_sign_in_hands_on_the_mark_that_its_refresh_landed_on_the_stored_one(
) {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![refusing_until_released()], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap();
    let mgr = Arc::new(mgr);
    let first = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (token_posts(&up) == 1).then_some(())
    })
    .await;
    // The first caller goes away while its refresh runs on in a task of its own, so the case reads one caller's answer.
    first.abort();
    let second = sign_in_again(&store, "rt2");
    let mut replaced = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire_for(&second, None).await }
    });
    settled().await;
    sign_in_again(&store, "rt3");
    up.release();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), &mut replaced).await;
    replaced.abort();
    let answer = answer.expect("the call ended inside its bound").unwrap();
    let Err(AcquireError::ReauthRequired(Some(mark))) = &answer else {
        panic!("{answer:?}");
    };
    assert_eq!((mark.incarnation, mark.lifecycle_generation), (1, 3));
    assert_eq!(
        store.credential_metadata("a").unwrap().unwrap().last_error,
        None,
        "the call of the earlier sign-in records no last error on the stored sign-in's credential"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_acquisition_whose_row_was_replaced_under_it_takes_no_token_of_the_replacing_sign_in() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![refusing_until_released()], now).await;
    up.set_rule_after(1, "/v1/oauth/token", token_answer());
    store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap();
    let mgr = Arc::new(mgr);
    let first = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (token_posts(&up) == 1).then_some(())
    })
    .await;
    // Gone for the reason the case above gives.
    first.abort();
    let second = sign_in_again(&store, "rt2");
    let mut replaced = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire_for(&second, None).await }
    });
    settled().await;
    sign_in_again(&store, "rt3");
    up.release();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), &mut replaced).await;
    replaced.abort();
    let answer = answer.expect("the call ended inside its bound").unwrap();
    assert!(matches!(answer, Err(AcquireError::Stale)), "{answer:?}");
    assert_eq!(
        store.credential_metadata("a").unwrap().unwrap().last_error,
        None,
        "a token of another sign-in is no failure of this row"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_read_that_fails_on_the_replacing_row_answers_stale_to_the_earlier_sign_in() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let (mgr, store, up) = manager_on_file(vec![], now.clone(), &path).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("at-1"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 1_000_000,
                expires_at: 4_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let first = store.account("a").unwrap().unwrap();
    // An hour from its expiry the token stands past its margin of five minutes, so the call caches it with no refresh.
    mgr.acquire_for(&first, None).await.unwrap();
    // A minute from its expiry the cached token stands inside its margin, so the next call refreshes it.
    now.store(4_540_000, Ordering::SeqCst);
    // No invalidate follows, as for a caller whose cache hit came ahead of the pairing's invalidate.
    sign_in_again(&store, "rt2");
    // Bytes that the key does not open, so the refresh read fails behind its read of the replacing row.
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute(
        "UPDATE credentials SET sealed = zeroblob(length(sealed)) WHERE account_id = 'a'",
        [],
    )
    .unwrap();
    drop(raw);
    let answer = mgr.acquire_for(&first, None).await;
    assert!(matches!(answer, Err(AcquireError::Stale)), "{answer:?}");
    up.shutdown().await;
}

/// A bundle issued at `1_000_000` with an hour to its expiry, past the refresh margin until its last five minutes, so
/// an acquisition serves it with no refresh.
fn bundle_past_the_margin(access_token: &str) -> NewBundle {
    NewBundle {
        access_token: Secret::new(access_token),
        refresh_token: Some(Secret::new("rt")),
        issued_at: 1_000_000,
        expires_at: 1_000_000 + 3_600_000,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    }
}

/// Deletes account `a` and creates it again under its id, as an operator does, so the row stands under the next
/// incarnation with its lifecycle generation at 1 again and no credential.
fn delete_and_create(store: &Store) {
    store.delete_account("a", "test").unwrap();
    store
        .insert_account(&AccountRow {
            identity: Some(phoebis_store::Identity {
                account_uuid: "00000000-0000-4000-8000-000000000001".into(),
                email: "test@example.invalid".into(),
                organization_uuid: None,
            }),
            ..AccountRow::for_tests("a", AccountKind::Oauth)
        })
        .unwrap();
}

#[tokio::test]
async fn an_acquisition_under_a_row_that_a_re_pairing_replaced_answers_stale_and_no_token() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &bundle_past_the_margin("first"))
        .unwrap();
    let first = store.account("a").unwrap().unwrap();
    // No acquisition under the first row ahead of the replacement, so no cached token of that row hides the stored
    // bundle.
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .set_state("a", AccountState::Ready, StateCause::Operator)
        .unwrap();
    store
        .commit_credentials(
            "a",
            1,
            lifecycle,
            None,
            None,
            &bundle_past_the_margin("second"),
        )
        .unwrap();
    let answer = mgr.acquire_for(&first, Some(1)).await;
    assert!(matches!(answer, Err(AcquireError::Stale)), "{answer:?}");
    up.shutdown().await;
}

#[tokio::test]
async fn an_acquisition_under_the_row_of_an_earlier_holder_answers_stale() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &bundle_past_the_margin("first"))
        .unwrap();
    let first = store.account("a").unwrap().unwrap();
    // No acquisition ahead of the replacement, for the reason the case above gives. The created row's lifecycle and its
    // credential's generation read 1, as the first row's do.
    delete_and_create(&store);
    store
        .commit_credentials("a", 2, 1, None, None, &bundle_past_the_margin("second"))
        .unwrap();
    let answer = mgr.acquire_for(&first, Some(1)).await;
    assert!(matches!(answer, Err(AcquireError::Stale)), "{answer:?}");
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_that_fails_behind_a_delete_and_a_create_answers_its_failure_and_no_token() {
    let now = Arc::new(AtomicI64::new(1_120_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        })),
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    // 80 s left of a 400 s lifetime: inside the 100 s margin, so the acquisition refreshes the token while it works.
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
        .unwrap();
    let first = store.account("a").unwrap().unwrap();
    let mgr = Arc::new(mgr);
    let refreshing = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire_for(&first, None).await }
    });
    fake_upstream::wait_for(std::time::Duration::from_secs(5), || {
        (token_posts(&up) == 1).then_some(())
    })
    .await;
    // The created row's bundle reads both generations at 1, as the bundle that the refresh read does, and has not
    // expired.
    delete_and_create(&store);
    store
        .commit_credentials("a", 2, 1, None, None, &bundle_past_the_margin("second"))
        .unwrap();
    up.release();
    let answer = tokio::time::timeout(std::time::Duration::from_secs(5), refreshing)
        .await
        .expect("the call ended inside its bound")
        .unwrap();
    assert!(
        matches!(answer, Err(AcquireError::Unavailable(_))),
        "{answer:?}"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_reauth_verdict_from_a_previous_incarnation_is_dropped() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        })),
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let mgr = Arc::new(mgr);
    let refreshing = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while up.requests().is_empty() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("the refresh reached the token endpoint");

    // The operator deletes the slot and creates it again under the same id while the token request is in
    // flight. Both generations read 1 again, so only the incarnation tells the two holders apart.
    store.delete_account("a", "test").unwrap();
    store
        .insert_account(&AccountRow {
            identity: Some(phoebis_store::Identity {
                account_uuid: "00000000-0000-4000-8000-000000000001".into(),
                email: "test@example.invalid".into(),
                organization_uuid: None,
            }),
            ..AccountRow::for_tests("a", AccountKind::Oauth)
        })
        .unwrap();
    store
        .commit_credentials(
            "a",
            2,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("fresh"),
                refresh_token: Some(Secret::new("rt2")),
                issued_at: 1_000_000,
                expires_at: 1_000_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    up.release();
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(5), refreshing)
        .await
        .expect("the refresh finished")
        .unwrap();
    assert!(matches!(outcome, Err(AcquireError::ReauthRequired(..))));

    assert_eq!(
        store.account("a").unwrap().unwrap().state,
        AccountState::Ready,
        "the verdict was about the holder the id had before"
    );
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "fresh",
        "and the new holder serves its own bundle"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_late_invalid_grant_leaves_a_re_paired_bundle_alone() {
    // A re-pairing without a disconnect keeps the lifecycle generation, so the bundle generation is the only
    // thing that says this verdict is about credentials nobody uses any more.
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        })),
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    let stale = store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap()
        .generation;
    let mgr = Arc::new(mgr);
    let refreshing = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    while up.requests().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }

    // The operator pairs the slot again while the token request is still in flight. No disconnect, so the
    // lifecycle generation does not move.
    store
        .commit_credentials(
            "a",
            1,
            1,
            Some(stale),
            None,
            &NewBundle {
                access_token: Secret::new("fresh"),
                refresh_token: Some(Secret::new("rt2")),
                issued_at: 1_000_000,
                expires_at: 1_000_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    up.release();
    assert!(matches!(
        refreshing.await.unwrap(),
        Err(AcquireError::ReauthRequired(..))
    ));

    assert!(
        matches!(
            store.account("a").unwrap().unwrap().state,
            AccountState::Ready
        ),
        "the rejected refresh token is not the one the slot now holds"
    );
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "fresh",
        "the account keeps serving the bundle that replaced the rejected one"
    );
    assert_eq!(
        up.requests().len(),
        1,
        "the re-paired bundle is nowhere near its margin, so nothing is refreshed"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_attempt_another_holder_of_the_id_left_is_closed_at_start_rather_than_quarantining() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let (mgr, store, up) = manager_on_file(vec![], now, &path).await;
    let generation = store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap()
        .generation;
    // The generations match the stored bundle; only the incarnation says the attempt is not this holder's.
    // No entry of the store opens an attempt under an incarnation the row does not hold, but a registry that an
    // earlier build wrote can hold one, so the case writes the row through a raw connection.
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute(
        "INSERT INTO refresh_attempts (account_id, incarnation, lifecycle_generation, \
         credential_generation, started_at) VALUES ('a', 2, 1, ?1, 1000000)",
        rusqlite::params![generation as i64],
    )
    .unwrap();
    drop(raw);
    assert!(mgr.recover_on_start().unwrap().is_empty());
    assert_eq!(
        store.account("a").unwrap().unwrap().state,
        AccountState::Ready
    );
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    assert_eq!(
        store
            .last_refresh_attempt("a", 2)
            .unwrap()
            .unwrap()
            .detail
            .as_deref(),
        Some("superseded")
    );
    assert_eq!(
        store
            .refresh_histories(&[("a", 2)], 1)
            .unwrap()
            .remove("a")
            .unwrap()
            .attempts[0]
            .cause
            .as_deref(),
        Some("superseded")
    );
    up.shutdown().await;
}

/// The shape a power loss between the durable intent and the commit leaves: the attempt's row on disk and the
/// credentials still the bundle it named. A row whose bundle a later commit replaced is closed `superseded`
/// instead, which `an_attempt_another_holder_of_the_id_left_is_closed_at_start_rather_than_quarantining` and the
/// store's `a_commit_supersedes_an_attempt_left_open_by_the_bundle_it_replaces` cover.
#[tokio::test]
async fn an_attempt_row_without_its_commit_quarantines_the_account_at_start() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
        .unwrap();
    open_attempt(&store, "a");

    assert_eq!(mgr.recover_on_start().unwrap(), vec!["a".to_string()]);
    assert_eq!(
        store.account("a").unwrap().unwrap().state,
        AccountState::ReauthRequired
    );
    let attempt = store.last_refresh_attempt("a", 1).unwrap().unwrap();
    assert_eq!(
        (attempt.outcome, attempt.detail.as_deref()),
        (Some(OutcomeWord::Failed), Some("quarantined at start"))
    );
    up.shutdown().await;
}

#[tokio::test]
async fn an_unreadable_credential_row_quarantines_its_account_instead_of_failing_the_start() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let (mgr, store, up) = manager_on_file(vec![], now, &path).await;
    store
        .insert_account(&AccountRow::for_tests("b", AccountKind::Oauth))
        .unwrap();
    let bundle = || NewBundle {
        access_token: Secret::new("old"),
        refresh_token: Some(Secret::new("rt")),
        issued_at: 0,
        expires_at: 1,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    };
    store
        .commit_credentials("a", 1, 1, None, None, &bundle())
        .unwrap();
    store
        .commit_credentials("b", 1, 1, None, None, &bundle())
        .unwrap();
    open_attempt(&store, "a");
    open_attempt(&store, "b");
    // What a damaged row, a truncated write, or a storage key that no longer opens this row looks like from
    // here: the bundle cannot be compared against the attempt at all.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE credentials SET sealed = zeroblob(length(sealed)) WHERE account_id = 'a'",
            [],
        )
        .unwrap();
    assert!(store.credentials("a").is_err());

    let quarantined = mgr.recover_on_start().unwrap();
    assert_eq!(
        quarantined,
        vec!["a".to_string(), "b".to_string()],
        "the account nobody can read is recovered like any other, and does not stop the one after it"
    );
    for account in ["a", "b"] {
        assert!(
            matches!(
                store.account(account).unwrap().unwrap().state,
                AccountState::ReauthRequired
            ),
            "{account} was left unrecovered"
        );
    }
    assert!(store.pending_refresh_attempts().unwrap().is_empty());
    up.shutdown().await;
}

#[tokio::test]
async fn a_lost_response_after_a_re_pair_quarantines_rather_than_serving_the_replaced_token() {
    // The fallback that keeps a usable token through an uncertain rotation must not reach back for a bundle
    // the account no longer has: by the time this resolves, the token it captured has been replaced.
    let now = Arc::new(AtomicI64::new(1_120_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Gated(Box::new(Respond::CloseAfterRequest)),
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    // 80 s left of a 400 s lifetime: inside the 100 s margin, so the refresh runs while the token still works.
    let stale = store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 800_000,
                expires_at: 1_200_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap()
        .generation;
    let mgr = Arc::new(mgr);
    let refreshing = tokio::spawn({
        let mgr = mgr.clone();
        async move { mgr.acquire("a").await }
    });
    while up.requests().is_empty() {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
    store
        .commit_credentials(
            "a",
            1,
            1,
            Some(stale),
            None,
            &NewBundle {
                access_token: Secret::new("fresh"),
                refresh_token: Some(Secret::new("rt2")),
                issued_at: 1_120_000,
                expires_at: 1_120_000 + 3_600_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    up.release();

    assert!(
        matches!(refreshing.await.unwrap(), Err(AcquireError::Quarantined)),
        "the token this refresh captured is not the account's any more, however usable it still looks"
    );
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "fresh",
        "the bundle that replaced it is served by the next call"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_that_rotates_nothing_answers_that_no_newer_token_exists() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 503,
            headers: vec![],
            body: b"{}".to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now.clone()).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("rt")),
                issued_at: 1_000_000,
                expires_at: 1_400_000,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    assert!(
        matches!(
            mgr.refresh_now(&row, 1).await,
            Err(AcquireError::NotRefreshed)
        ),
        "the token endpoint rotated nothing, so the rejected generation is still all there is"
    );
    assert_eq!(up.requests().len(), 1);
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "old",
        "the unexpired stored token is still served to everything that has not been rejected"
    );
    assert_eq!(
        store.account("a").unwrap().unwrap().state,
        AccountState::Ready,
        "a token endpoint having a bad minute is not a reason to ask for re-pairing"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_traces_its_steps() {
    let (lines, _guard) = common::capture_tracing();

    let now = Arc::new(AtomicI64::new(1_000_000));
    let rule = Rule {
        path_prefix: "/v1/oauth/token".into(),
        respond: Respond::Json {
            status: 400,
            headers: vec![],
            body: br#"{"error":"invalid_grant","error_description":"revoked"}"#.to_vec(),
        },
    };
    let (mgr, store, up) = manager_with(vec![rule], now).await;
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                access_token: Secret::new("old"),
                refresh_token: Some(Secret::new("sk-ant-ort01-PLACEHOLDER")),
                issued_at: 0,
                expires_at: 1,
                refresh_expires_at: None,
                scopes: "user:profile user:inference".into(),
            },
        )
        .unwrap();
    assert!(matches!(
        mgr.acquire("a").await,
        Err(AcquireError::ReauthRequired(..))
    ));
    up.shutdown().await;

    let lines = lines.lock().unwrap();
    let text = lines.join("\n");
    assert!(
        lines.iter().all(|line| line.contains("account=a ")),
        "every event carries the account id: {text}"
    );
    assert_eq!(
        lines.len(),
        4,
        "one line per step, the attempt opened, the request sent, the status read and the outcome resolved: {text}"
    );
    assert!(
        !text.contains("sk-ant-"),
        "a token reached the trace: {text}"
    );
    assert!(
        !text.contains("refresh_token="),
        "a refresh token reached the trace: {text}"
    );
}

/// A replay the upstream rejects after the operator paired the slot again refuses a credential the pairing already
/// replaced: the cache keeps the replacement, and an acquisition that names no generation serves it.
#[tokio::test]
async fn a_replay_refused_after_a_re_pairing_leaves_the_replacement_serving() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    let bundle = |token: &str| NewBundle {
        access_token: Secret::new(token),
        refresh_token: Some(Secret::new("rt")),
        issued_at: 1_000_000,
        expires_at: 1_000_000 + 3_600_000,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    };
    let replayed = store
        .commit_credentials("a", 1, 1, None, None, &bundle("replayed"))
        .unwrap()
        .generation;
    let row = store.account("a").unwrap().unwrap();
    let token = mgr.acquire_for(&row, Some(replayed)).await.unwrap();
    assert_eq!(token.secret.expose(), "replayed", "the replay's token");
    // The operator pairs the slot again while the replay is upstream. No disconnect, so the lifecycle stays.
    store
        .commit_credentials("a", 1, 1, Some(replayed), None, &bundle("paired"))
        .unwrap();
    mgr.invalidate("a");
    mgr.refuse_rejected(&row, replayed).await;
    assert_eq!(
        mgr.acquire("a").await.unwrap().secret.expose(),
        "paired",
        "the usage poll's acquisition serves the replacement"
    );
    assert_eq!(
        mgr.acquire_for(&row, None).await.unwrap().secret.expose(),
        "paired",
        "so does a leg still carrying the row it was admitted on"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_that_meets_an_attempt_in_flight_sends_nothing_and_answers_quarantined() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now).await;
    store
        .commit_credentials("a", 1, 1, None, None, &expired_bundle("rt"))
        .unwrap();
    // Another refresh of the account in flight, opened through the store's read as the job opens its own.
    let staged = store
        .read_for_refresh("a", true, |_| true, |_| true)
        .map_err(|failure| failure.error)
        .unwrap();
    assert!(matches!(
        staged.map(|read| read.attempt),
        Some(RefreshAttempt::Opened(_))
    ));

    let answer = mgr.acquire("a").await;
    assert!(
        matches!(answer, Err(AcquireError::Quarantined)),
        "{answer:?}"
    );
    assert_eq!(
        token_posts(&up),
        0,
        "the refresh token of an attempt in flight is not sent again"
    );
    up.shutdown().await;
}

#[tokio::test]
async fn a_refresh_of_a_row_marked_under_a_warm_cache_sends_nothing() {
    let now = Arc::new(AtomicI64::new(1_000_000));
    let (mgr, store, up) = manager_with(vec![], now.clone()).await;
    // 200 s left of a 400 s lifetime, outside the 100 s margin, so the first acquisition warms the cache unrefreshed.
    store
        .commit_credentials("a", 1, 1, None, None, &old_bundle(1_200_000))
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    assert_eq!(
        mgr.acquire_for(&row, None).await.unwrap().secret.expose(),
        "old"
    );
    store
        .set_state("a", AccountState::ReauthRequired, StateCause::AuthFailed)
        .unwrap();
    // Inside the margin, so the warm row's acquisition starts the refresh, which reads the marked row.
    now.store(1_150_000, Ordering::SeqCst);

    let answer = mgr.acquire_for(&row, None).await;
    assert!(
        matches!(answer, Err(AcquireError::ReauthRequired(None))),
        "{answer:?}"
    );
    assert_eq!(
        token_posts(&up),
        0,
        "a marked account's refresh token is not sent"
    );
    up.shutdown().await;
}
