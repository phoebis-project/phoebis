use phoebis_store::{
    crypto, AccountKind, AccountRow, AccountState, AttemptOutcome, Identity, NewBundle,
    OutcomeWord, RefreshAttempt, RefreshReadError, Secret, StateCause, StorageKey, Store,
    StoreError,
};
use serde_json::json;

/// The wall clock, for a case that reads no stamp.
fn wall() -> phoebis_store::Clock {
    std::sync::Arc::new(|| jiff::Timestamp::now().as_millisecond())
}

fn account(id: &str) -> AccountRow {
    AccountRow {
        state: AccountState::Unpaired,
        ..AccountRow::for_tests(id, AccountKind::Oauth)
    }
}

fn bundle(token: &str) -> NewBundle {
    NewBundle {
        access_token: Secret::new(token),
        refresh_token: Some(Secret::new("rt-1")),
        issued_at: 1_799_996_400_000,
        expires_at: 1_800_000_000_000,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    }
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

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    hay.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn credentials_round_trip_encrypted_and_generation_increments() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("router.sqlite");
    let store = Store::open(&path, &StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let g1 = store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap()
        .generation;
    let g2 = store
        .commit_credentials("a", 1, 1, Some(g1), None, &bundle("at-2"))
        .unwrap()
        .generation;
    assert!(g2 > g1);
    let got = store.credentials("a").unwrap().unwrap();
    assert_eq!(got.access_token.expose(), "at-2");
    assert_eq!(got.issued_at, 1_799_996_400_000);
    assert_eq!(got.generation, g2);
    // The sealed column as the file holds it, read through a connection of the case's own.
    let raw = rusqlite::Connection::open(&path).unwrap();
    let mut sealed_rows = raw.prepare("SELECT sealed FROM credentials").unwrap();
    for sealed in sealed_rows
        .query_map([], |row| row.get::<_, Vec<u8>>(0))
        .unwrap()
    {
        let sealed = sealed.unwrap();
        assert!(
            !contains(&sealed, b"at-2"),
            "access token bytes found in a sealed blob"
        );
        assert!(
            !contains(&sealed, b"rt-1"),
            "refresh token bytes found in a sealed blob"
        );
    }
}

#[test]
fn sealed_blobs_open_only_with_their_key_row_and_generation() {
    let key = StorageKey::generate();
    let (nonce, sealed) = crypto::seal(&key, "a:1", br#"{"access_token":"at-1"}"#).unwrap();
    assert_eq!(
        crypto::open(&key, "a:1", &nonce, &sealed).unwrap(),
        br#"{"access_token":"at-1"}"#
    );
    assert!(
        crypto::open(&StorageKey::generate(), "a:1", &nonce, &sealed).is_err(),
        "another key"
    );
    let mut tampered = sealed.clone();
    tampered[0] ^= 0x01;
    assert!(
        crypto::open(&key, "a:1", &nonce, &tampered).is_err(),
        "modified ciphertext"
    );
    assert!(
        crypto::open(&key, "b:1", &nonce, &sealed).is_err(),
        "another account row"
    );
    assert!(
        crypto::open(&key, "a:2", &nonce, &sealed).is_err(),
        "another generation"
    );
}

#[test]
fn disconnect_revokes_both_credential_kinds() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    store
        .set_api_key_secret("a", &Secret::new("sk-ant-api03-x"))
        .unwrap();
    open_attempt(&store, "a");
    let bumped = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    assert!(store.credentials("a").unwrap().is_none());
    assert!(
        store.api_key_secret("a").unwrap().is_none(),
        "disconnect revokes the API key too"
    );
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "disconnect resolves the attempt left open from before it"
    );
    store
        .commit_credentials("a", 1, bumped, None, None, &bundle("at-2"))
        .unwrap();
    assert!(
        matches!(
            store
                .read_for_refresh("a", true, |_| true, |_| true)
                .map_err(|failure| failure.error)
                .unwrap()
                .map(|read| read.attempt),
            Some(RefreshAttempt::Opened(_))
        ),
        "the refresh gate is clear again on the new lifecycle generation"
    );
}

const BLOCK: &str = r#"{"eligible":true,"grants":[]}"#;

/// Account `a`'s stored limit reset block and the instant of the read that wrote it.
fn stored_block(store: &Store) -> (Option<serde_json::Value>, Option<i64>) {
    let extras = store.account_extras_of("a").unwrap().unwrap();
    let block = extras
        .limit_resets
        .map(|text| serde_json::from_str(&text).unwrap());
    (block, extras.limit_resets_read_at)
}

#[test]
fn a_block_read_for_a_replaced_holder_lands_nothing() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let bumped = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    assert!(
        !store
            .set_limit_resets("a", 1, 1, 0, Some(BLOCK), 5_000)
            .unwrap(),
        "the read started under the lifecycle generation from before the disconnect"
    );
    assert_eq!(stored_block(&store), (None, None));
    assert!(store
        .set_limit_resets("a", 1, bumped, 0, Some(BLOCK), 6_000)
        .unwrap());
    assert_eq!(
        stored_block(&store),
        (Some(json!({"eligible": true, "grants": []})), Some(6_000))
    );
}

#[test]
fn a_block_write_from_before_a_fold_or_a_pairing_lands_nothing() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    assert!(store
        .set_limit_resets("a", 1, 1, 0, Some(BLOCK), 5_000)
        .unwrap());
    assert!(store
        .fold_limit_resets("a", 1, 1, 0, |_| Some(
            r#"{"eligible":false,"grants":[]}"#.to_owned()
        ))
        .unwrap());
    assert!(
        !store
            .set_limit_resets("a", 1, 1, 0, Some(BLOCK), 6_000)
            .unwrap(),
        "the read started before the fold, so its block would bring the used reset back"
    );
    assert_eq!(
        stored_block(&store),
        (Some(json!({"eligible": false, "grants": []})), Some(5_000))
    );
    store
        .commit_pairing("a", 1, 1, None, &bundle("at-1"))
        .unwrap();
    assert!(
        !store
            .set_limit_resets("a", 1, 1, 1, Some(BLOCK), 7_000)
            .unwrap(),
        "the read started under the pairing before this one"
    );
    assert_eq!(stored_block(&store), (None, None));
    assert!(store
        .set_limit_resets("a", 1, 1, 2, Some(BLOCK), 8_000)
        .unwrap());
    assert_eq!(stored_block(&store).1, Some(8_000));
}

#[test]
fn a_fold_from_before_a_pairing_folds_nothing() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_pairing("a", 1, 1, None, &bundle("at-1"))
        .unwrap();
    assert!(store
        .set_limit_resets("a", 1, 1, 1, Some(BLOCK), 5_000)
        .unwrap());
    assert!(
        !store
            .fold_limit_resets("a", 1, 1, 0, |_| Some(
                r#"{"eligible":false,"grants":[]}"#.to_owned()
            ))
            .unwrap(),
        "the claim started under the pairing before this one"
    );
    assert_eq!(
        stored_block(&store).0,
        Some(json!({"eligible": true, "grants": []}))
    );
}

#[test]
fn a_deleted_accounts_block_write_and_fold_land_nothing_on_the_slot_that_took_its_id() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store.delete_account("a", "test").unwrap();
    store.insert_account(&account("a")).unwrap();
    // The new row restarts its lifecycle generation at 1 and its epoch at 0, so only the incarnation tells the
    // deleted holder's read and claim from the new account's.
    assert!(
        !store
            .set_limit_resets("a", 1, 1, 0, Some(BLOCK), 5_000)
            .unwrap(),
        "the read started under the deleted account"
    );
    assert_eq!(stored_block(&store), (None, None));
    assert!(store
        .set_limit_resets("a", 2, 1, 0, Some(BLOCK), 6_000)
        .unwrap());
    assert!(
        !store
            .fold_limit_resets("a", 1, 1, 0, |_| Some(
                r#"{"eligible":false,"grants":[]}"#.to_owned()
            ))
            .unwrap(),
        "the claim started under the deleted account"
    );
    assert_eq!(
        stored_block(&store),
        (Some(json!({"eligible": true, "grants": []})), Some(6_000))
    );
}

#[test]
fn deleting_an_account_ends_its_pending_refresh_attempt() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    open_attempt(&store, "a");
    store.delete_account("a", "test").unwrap();
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "the attempt was the deleted holder's"
    );
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 2, 1, None, None, &bundle("at-2"))
        .unwrap();
    assert!(
        matches!(
            store
                .read_for_refresh("a", true, |_| true, |_| true)
                .map_err(|failure| failure.error)
                .unwrap()
                .map(|read| read.attempt),
            Some(RefreshAttempt::Opened(_))
        ),
        "so the next holder's first refresh is not blocked by it"
    );
}

#[test]
fn an_attempt_carries_the_incarnation_it_began_under() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    let id = open_attempt(&store, "a");
    store
        .resolve_refresh_attempt(
            id,
            1,
            AttemptOutcome::Failed {
                cause: "rejected".into(),
                detail: "rejected".into(),
            },
        )
        .unwrap();
    store.delete_account("a", "test").unwrap();
    store.insert_account(&account("a")).unwrap();
    assert!(
        store.last_refresh_attempt("a", 2).unwrap().is_none(),
        "the settled attempt is the previous holder's history, not the new one's"
    );
    assert_eq!(
        store
            .last_refresh_attempt("a", 1)
            .unwrap()
            .unwrap()
            .detail
            .as_deref(),
        Some("rejected"),
        "and it stays under the incarnation it began under"
    );
    store
        .commit_credentials("a", 2, 1, None, None, &bundle("at-2"))
        .unwrap();
    open_attempt(&store, "a");
    assert_eq!(
        store
            .pending_refresh_attempts()
            .unwrap()
            .iter()
            .map(|a| a.incarnation)
            .collect::<Vec<_>>(),
        vec![2]
    );
}

#[test]
fn an_in_flight_attempt_blocks_a_new_one_and_an_uncertain_one_does_not() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    let id = open_attempt(&store, "a");
    store
        .resolve_refresh_attempt(
            id,
            1,
            AttemptOutcome::Uncertain {
                cause: "response_lost".into(),
                detail: "response lost".into(),
            },
        )
        .unwrap();
    assert!(
        matches!(
            store
                .read_for_refresh("a", true, |_| true, |_| true)
                .map_err(|failure| failure.error)
                .unwrap()
                .map(|read| read.attempt),
            Some(RefreshAttempt::Opened(_))
        ),
        "the manager's floor spaces the retry, not the store"
    );
    assert!(
        matches!(
            store
                .read_for_refresh("a", true, |_| true, |_| true)
                .map_err(|failure| failure.error)
                .unwrap()
                .map(|read| read.attempt),
            Some(RefreshAttempt::Pending)
        ),
        "the retry still in flight blocks a third"
    );
}

#[test]
fn a_commit_resolves_its_attempt_in_the_same_transaction() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let g = store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap()
        .generation;
    let id = open_attempt(&store, "a");
    store
        .commit_credentials("a", 1, 1, Some(g), Some(id), &bundle("at-2"))
        .unwrap();
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "a commit leaves no attempt behind"
    );
    assert_eq!(
        store.last_refresh_attempt("a", 1).unwrap().unwrap().outcome,
        Some(OutcomeWord::Committed),
        "the commit's own attempt is the one that committed"
    );
}

#[test]
fn a_commit_supersedes_an_attempt_left_open_by_the_bundle_it_replaces() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let g = store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap()
        .generation;
    let id = open_attempt(&store, "a");
    store
        .resolve_refresh_attempt(
            id,
            1,
            AttemptOutcome::Uncertain {
                cause: "response_lost".into(),
                detail: "response lost".into(),
            },
        )
        .unwrap();
    // A pairing confirmation commits a bundle of its own and has no attempt to name.
    store
        .commit_credentials("a", 1, 1, Some(g), None, &bundle("at-2"))
        .unwrap();
    let attempt = store.last_refresh_attempt("a", 1).unwrap().unwrap();
    assert_eq!(attempt.outcome, Some(OutcomeWord::Failed));
    assert_eq!(attempt.detail.as_deref(), Some("superseded"));
    assert!(
        store.pending_refresh_attempts().unwrap().is_empty(),
        "the committed bundle answers what the attempt was waiting on"
    );
    assert!(
        matches!(
            store
                .read_for_refresh("a", true, |_| true, |_| true)
                .map_err(|failure| failure.error)
                .unwrap()
                .map(|read| read.attempt),
            Some(RefreshAttempt::Opened(_))
        ),
        "the new bundle can be refreshed"
    );
}

#[test]
fn stale_generation_is_rejected() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let g1 = store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap()
        .generation;
    let _g2 = store
        .commit_credentials("a", 1, 1, Some(g1), None, &bundle("at-2"))
        .unwrap();
    assert!(matches!(
        store.commit_credentials("a", 1, 1, Some(g1), None, &bundle("at-3")),
        Err(StoreError::Stale)
    ));
    let bumped = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    assert!(matches!(
        store.commit_credentials("a", 1, 1, None, None, &bundle("at-4")),
        Err(StoreError::Disconnected)
    ));
    assert!(
        store.credentials("a").unwrap().is_none(),
        "disconnect deletes credentials"
    );
    assert_eq!(
        store.account("a").unwrap().unwrap().lifecycle_generation,
        bumped
    );
}

#[test]
fn a_missing_refresh_token_keeps_the_previous_one() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let g1 = store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap()
        .generation;
    let mut b = bundle("at-2");
    b.refresh_token = None;
    let committed = store
        .commit_credentials("a", 1, 1, Some(g1), None, &b)
        .unwrap();
    assert_eq!(
        committed.refresh_token.as_ref().map(Secret::expose),
        Some("rt-1")
    );
    assert_eq!(
        store
            .credentials("a")
            .unwrap()
            .unwrap()
            .refresh_token
            .unwrap()
            .expose(),
        "rt-1"
    );
}

#[test]
fn a_refresh_keeps_the_stored_refresh_end_it_leaves_out_and_a_pairing_stores_its_own() {
    let (first_end, second_end) = (Some(1_802_588_400_000), Some(1_805_180_400_000));
    let ending = |token: &str, end: Option<i64>| NewBundle {
        refresh_expires_at: end,
        ..bundle(token)
    };
    let stored_end = |store: &Store| {
        store
            .credential_metadata("a")
            .unwrap()
            .unwrap()
            .refresh_expires_at
    };

    // `bundle` names a refresh token, so a body that carries the end only with the token fails the first read.
    let refreshed = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    refreshed.insert_account(&account("a")).unwrap();
    let g1 = refreshed
        .commit_credentials("a", 1, 1, None, None, &ending("at-1", first_end))
        .unwrap()
        .generation;
    let g2 = refreshed
        .commit_credentials("a", 1, 1, Some(g1), None, &ending("at-2", None))
        .unwrap();
    assert_eq!(g2.refresh_expires_at, Some(1_802_588_400_000));
    let kept = stored_end(&refreshed);
    refreshed
        .commit_credentials(
            "a",
            1,
            1,
            Some(g2.generation),
            None,
            &ending("at-3", second_end),
        )
        .unwrap();
    let replaced = stored_end(&refreshed);

    let paired = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    paired.insert_account(&account("a")).unwrap();
    let g1 = paired
        .commit_pairing("a", 1, 1, None, &ending("at-1", first_end))
        .unwrap();
    paired
        .commit_pairing("a", 1, 1, Some(g1), &ending("at-2", None))
        .unwrap();
    let cleared = stored_end(&paired);

    assert_eq!([kept, replaced, cleared], [first_end, second_end, None]);
}

#[test]
fn only_one_refresh_attempt_can_be_pending() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    let id = open_attempt(&store, "a");
    assert!(matches!(
        store
            .read_for_refresh("a", true, |_| true, |_| true)
            .map_err(|failure| failure.error)
            .unwrap()
            .map(|read| read.attempt),
        Some(RefreshAttempt::Pending)
    ));
    store
        .resolve_refresh_attempt(
            id,
            1,
            AttemptOutcome::Uncertain {
                cause: "response_lost".into(),
                detail: "response lost".into(),
            },
        )
        .unwrap();
    assert_eq!(
        store.pending_refresh_attempts().unwrap().len(),
        1,
        "uncertain attempts stay listed for recovery"
    );
}

#[test]
fn a_refresh_read_whose_row_declines_reads_no_credential() {
    let dir = tempfile::tempdir().unwrap();
    let key = StorageKey::generate();
    let path = dir.path().join("router.sqlite");
    let store = Store::open(&path, &key, wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    drop(store);
    // Bytes that the key does not open, so a read of the credential fails the whole read.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute(
        "UPDATE credentials SET sealed = zeroblob(length(sealed)) WHERE account_id = 'a'",
        [],
    )
    .unwrap();
    drop(conn);
    let store = Store::open(&path, &key, wall()).unwrap();

    let declined = store.read_for_refresh("a", true, |_| false, |_| true);
    assert!(
        matches!(
            &declined,
            Ok(Some(read))
                if read.bundle.is_none() && matches!(read.attempt, RefreshAttempt::Declined)
        ),
        "a row that declines is answered with no bundle and no attempt"
    );
    assert!(
        matches!(
            store.read_for_refresh("a", true, |_| true, |_| true),
            Err(RefreshReadError {
                error: StoreError::Crypto,
                ..
            })
        ),
        "a row that lets the refresh go on reads the credential"
    );
}

#[test]
fn a_bogus_attempt_id_is_rejected_and_leaves_credentials_unchanged() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let g1 = store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap()
        .generation;
    assert!(matches!(
        store.commit_credentials("a", 1, 1, Some(g1), Some(999), &bundle("at-2")),
        Err(StoreError::AttemptNotFound(999))
    ));
    let got = store.credentials("a").unwrap().unwrap();
    assert_eq!(got.access_token.expose(), "at-1");
    assert_eq!(got.generation, g1);
}

#[test]
fn secret_debug_never_prints_the_value() {
    assert!(!format!("{:?}", Secret::new("hunter2")).contains("hunter2"));
}

#[test]
fn an_identity_is_bound_once_and_survives_a_disconnect() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    let bound = Identity {
        account_uuid: "uuid-1".into(),
        email: "one@example.invalid".into(),
        organization_uuid: Some("org-1".into()),
    };
    store.set_identity("a", &bound).unwrap();
    // Re-pairing the same upstream account may refresh the email or the organization it reports.
    store
        .set_identity(
            "a",
            &Identity {
                email: "renamed@example.invalid".into(),
                ..bound.clone()
            },
        )
        .unwrap();
    assert!(matches!(
        store.set_identity(
            "a",
            &Identity {
                account_uuid: "uuid-2".into(),
                ..bound.clone()
            }
        ),
        Err(StoreError::Stale)
    ));
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    store.bump_lifecycle("a", StateCause::Operator).unwrap();
    let after = store.account("a").unwrap().unwrap();
    assert!(store.credentials("a").unwrap().is_none());
    assert_eq!(after.identity.unwrap().account_uuid, "uuid-1");
    assert!(matches!(
        store.set_identity("missing", &bound),
        Err(StoreError::AccountNotFound(_))
    ));
}

#[test]
fn a_configuration_update_rewrites_the_kind_and_label() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .update_account_config("a", AccountKind::ApiKey, "Renamed")
        .unwrap();
    let row = store.account("a").unwrap().unwrap();
    assert_eq!(row.kind, AccountKind::ApiKey);
    assert_eq!(row.label, "Renamed");
    assert_eq!(row.state, AccountState::Unpaired);
    assert!(matches!(
        store.update_account_config("gone", AccountKind::Oauth, "Gone"),
        Err(StoreError::AccountNotFound(_))
    ));
}

#[test]
fn a_kind_change_is_refused_while_a_credential_is_stored() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    assert!(matches!(
        store.update_account_config("a", AccountKind::ApiKey, "a"),
        Err(StoreError::KindChange(_))
    ));
    // Only the kind is pinned by the stored bundle; the label still follows the file.
    store
        .update_account_config("a", AccountKind::Oauth, "Renamed")
        .unwrap();
    assert_eq!(store.account("a").unwrap().unwrap().label, "Renamed");

    store.insert_account(&account("b")).unwrap();
    store.set_api_key_secret("b", &Secret::new("sk-1")).unwrap();
    assert!(matches!(
        store.update_account_config("b", AccountKind::ApiKey, "b"),
        Err(StoreError::KindChange(_))
    ));
}

#[test]
fn a_deleted_incarnations_refresh_cannot_commit_into_the_slot_that_took_its_id() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    assert_eq!(store.account("a").unwrap().unwrap().incarnation, 1);
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    store.delete_account("a", "test").unwrap();
    store.insert_account(&account("a")).unwrap();
    assert_eq!(
        store.account("a").unwrap().unwrap().incarnation,
        2,
        "the id was used once before, so what stands there now is its second use"
    );
    store
        .commit_credentials("a", 2, 1, None, None, &bundle("fresh"))
        .unwrap();
    // Every generation restarted at 1 with the new row, so only the incarnation can tell these apart.
    assert!(matches!(
        store.commit_credentials("a", 1, 1, Some(1), None, &bundle("from-the-dead")),
        Err(StoreError::Disconnected)
    ));
    assert_eq!(
        store
            .credentials("a")
            .unwrap()
            .unwrap()
            .access_token
            .expose(),
        "fresh",
        "the replacement keeps the credentials it was paired with"
    );
}

#[test]
fn an_attempt_of_a_deleted_incarnation_settles_nothing_on_the_slot_that_took_its_id() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    let stranded = open_attempt(&store, "a");
    store.delete_account("a", "test").unwrap();
    store.insert_account(&account("a")).unwrap();
    assert!(
        matches!(
            store.resolve_refresh_attempt(
                stranded,
                1,
                AttemptOutcome::Uncertain {
                    cause: "lost".into(),
                    detail: "lost".into()
                }
            ),
            Err(StoreError::AttemptNotFound(_))
        ),
        "the open attempt went with the holder it began under"
    );
    assert!(
        store.last_refresh_attempt("a", 2).unwrap().is_none(),
        "so nothing the deleted slot left behind quarantines the one that took its id"
    );
}

#[test]
fn resolved_refresh_attempts_are_listed_after_a_watermark() {
    // A clock held still, so every attempt settles in one millisecond.
    let held: phoebis_store::Clock = std::sync::Arc::new(|| 1_790_000_000_000);
    let store = Store::open_in_memory(&StorageKey::generate(), held).unwrap();
    store
        .insert_account(&AccountRow::for_tests("a", AccountKind::Oauth))
        .unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    let first = open_attempt(&store, "a");
    store
        .resolve_refresh_attempt(
            first,
            1,
            AttemptOutcome::Failed {
                cause: "transport".into(),
                detail: "transport".into(),
            },
        )
        .unwrap();
    let second = open_attempt(&store, "a");
    assert!(
        store
            .refresh_attempts_resolved_after(0, 0, 10)
            .unwrap()
            .iter()
            .all(|r| r.id == first),
        "an open attempt is not resolved"
    );
    store
        .resolve_refresh_attempt(second, 1, AttemptOutcome::Committed)
        .unwrap();
    let rows = store.refresh_attempts_resolved_after(0, 0, 10).unwrap();
    assert_eq!(
        rows.iter()
            .map(|r| (r.id, r.outcome.as_str(), r.detail.as_deref()))
            .collect::<Vec<_>>(),
        [
            (first, "failed", Some("transport")),
            (second, "committed", None)
        ]
    );
    assert_eq!(
        store
            .refresh_attempts_resolved_after(rows[1].resolved_at, rows[1].id, 10)
            .unwrap()
            .len(),
        0
    );
    // Rows that share a millisecond: paging by (resolved_at, id) crosses the batch boundary without a skip.
    let conn_rows: Vec<u64> = (0..5)
        .map(|i| {
            let id = open_attempt(&store, "a");
            store
                .resolve_refresh_attempt(
                    id,
                    1,
                    AttemptOutcome::Failed {
                        cause: "tie".into(),
                        detail: format!("tie {i}"),
                    },
                )
                .unwrap();
            id
        })
        .collect();
    let page = store
        .refresh_attempts_resolved_after(rows[0].resolved_at, rows[0].id, 3)
        .unwrap();
    assert_eq!(page.len(), 3);
    let rest = store
        .refresh_attempts_resolved_after(page[2].resolved_at, page[2].id, 10)
        .unwrap();
    assert_eq!(
        page.iter()
            .chain(rest.iter())
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        std::iter::once(second).chain(conn_rows).collect::<Vec<_>>(),
        "every row once, in order"
    );
}

#[test]
fn the_newest_settled_attempt_is_the_mirrors_starting_watermark() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    assert_eq!(store.newest_resolved_refresh_attempt().unwrap(), None);
    let first = open_attempt(&store, "a");
    store
        .resolve_refresh_attempt(
            first,
            1,
            AttemptOutcome::Failed {
                cause: "transport".into(),
                detail: "transport".into(),
            },
        )
        .unwrap();
    let open = open_attempt(&store, "a");
    assert_eq!(
        store
            .newest_resolved_refresh_attempt()
            .unwrap()
            .map(|w| w.1),
        Some(first),
        "an attempt still open is not the newest settled one"
    );
    store
        .resolve_refresh_attempt(open, 1, AttemptOutcome::Committed)
        .unwrap();
    let rows = store.refresh_attempts_resolved_after(0, 0, 10).unwrap();
    assert_eq!(
        store.newest_resolved_refresh_attempt().unwrap(),
        Some((rows[1].resolved_at, rows[1].id)),
        "the watermark is the last row the cursor query would hand out"
    );
    assert_eq!(
        store
            .refresh_attempts_resolved_after(rows[1].resolved_at, rows[1].id, 10)
            .unwrap()
            .len(),
        0,
        "so a mirror starting there replays nothing"
    );
}

#[test]
fn a_holders_newest_settled_attempts_read_newest_first_within_the_bound_and_its_incarnation() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();
    let mut settled = Vec::new();
    for outcome in [
        AttemptOutcome::Failed {
            cause: "first".into(),
            detail: "first".into(),
        },
        AttemptOutcome::Committed,
        AttemptOutcome::Failed {
            cause: "third".into(),
            detail: "third".into(),
        },
    ] {
        let id = open_attempt(&store, "a");
        store.resolve_refresh_attempt(id, 1, outcome).unwrap();
        settled.push(id);
    }
    let open = open_attempt(&store, "a");
    let read = |incarnation: u64, limit: usize| {
        store
            .refresh_histories(&[("a", incarnation)], limit)
            .unwrap()
            .remove("a")
            .unwrap()
            .attempts
            .into_iter()
            .map(|a| (a.id, a.outcome.as_str().to_string(), a.detail))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        read(1, 16),
        [
            (settled[2], "failed".to_string(), Some("third".to_string())),
            (settled[1], "committed".to_string(), None),
            (settled[0], "failed".to_string(), Some("first".to_string())),
        ],
        "an unresolved attempt (outcome null) is left out, and the rest come newest first"
    );
    store
        .resolve_refresh_attempt(
            open,
            1,
            AttemptOutcome::Uncertain {
                cause: "lost".into(),
                detail: "lost".into(),
            },
        )
        .unwrap();
    assert_eq!(
        read(1, 2),
        [
            (open, "uncertain".to_string(), Some("lost".to_string())),
            (settled[2], "failed".to_string(), Some("third".to_string())),
        ],
        "an uncertain one is read, and the bound keeps the newest"
    );
    store.delete_account("a", "test").unwrap();
    store.insert_account(&account("a")).unwrap();
    assert!(
        read(2, 16).is_empty(),
        "the holder that took the id has no history of its own yet"
    );
    store
        .commit_credentials("a", 2, 1, None, None, &bundle("at-2"))
        .unwrap();
    let fresh = open_attempt(&store, "a");
    store
        .resolve_refresh_attempt(
            fresh,
            2,
            AttemptOutcome::Failed {
                cause: "fresh".into(),
                detail: "fresh".into(),
            },
        )
        .unwrap();
    assert_eq!(
        read(2, 16),
        [(fresh, "failed".to_string(), Some("fresh".to_string()))],
        "a previous holder's attempts are not this one's"
    );
    assert_eq!(
        read(1, 16).len(),
        3,
        "and the previous holder keeps its own"
    );
}

#[test]
fn one_refresh_history_read_answers_each_holders_own_attempts_and_end_under_its_id() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store.insert_account(&account("b")).unwrap();
    store
        .commit_credentials(
            "a",
            1,
            1,
            None,
            None,
            &NewBundle {
                refresh_expires_at: Some(1_800_500_000_000),
                ..bundle("at-a")
            },
        )
        .unwrap();
    let settle = |holder: &str, outcome: AttemptOutcome| {
        let id = open_attempt(&store, holder);
        store.resolve_refresh_attempt(id, 1, outcome).unwrap();
        id
    };
    let first = settle(
        "a",
        AttemptOutcome::Failed {
            cause: "first".into(),
            detail: "first".into(),
        },
    );
    let second = settle(
        "a",
        AttemptOutcome::Failed {
            cause: "second".into(),
            detail: "second".into(),
        },
    );
    // The read opens an attempt only over a stored credential, and the disconnect takes `b`'s out again.
    store
        .commit_credentials("b", 1, 1, None, None, &bundle("at-b"))
        .unwrap();
    let committed = settle("b", AttemptOutcome::Committed);
    store.bump_lifecycle("b", StateCause::Operator).unwrap();
    let mut histories = store.refresh_histories(&[("a", 1), ("b", 1)], 16).unwrap();
    let mut entry = |id: &str| {
        let history = histories.remove(id).unwrap();
        let attempts: Vec<_> = history
            .attempts
            .into_iter()
            .map(|a| (a.id, a.outcome.as_str(), a.detail))
            .collect();
        (attempts, history.refresh_expires_at)
    };
    assert_eq!(
        entry("a"),
        (
            vec![
                (second, "failed", Some("second".to_string())),
                (first, "failed", Some("first".to_string())),
            ],
            Some(1_800_500_000_000)
        ),
        "the first holder reads its own two attempts, newest first, and its stored end"
    );
    assert_eq!(
        entry("b"),
        (vec![(committed, "committed", None)], None),
        "the second reads its own attempt, and no end, since it holds no credential"
    );
}

#[test]
fn a_credential_error_is_recorded_refused_past_its_incarnation_and_cleared_by_the_next_commit() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 1, 1, None, None, &bundle("at-1"))
        .unwrap();

    assert!(store
        .record_credential_error("a", (1, 1), "refresh is waiting out a backoff")
        .unwrap());
    let metadata = store.credential_metadata("a").unwrap().unwrap();
    assert_eq!(
        metadata.last_error.as_deref(),
        Some("refresh is waiting out a backoff")
    );

    // The slot is deleted and recreated under the same id, so the incarnation the caller still holds no
    // longer names the row standing there: the write must not land on the replacement's credentials.
    store.delete_account("a", "test").unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_credentials("a", 2, 1, None, None, &bundle("at-2"))
        .unwrap();
    assert!(!store
        .record_credential_error("a", (1, 1), "stale write")
        .unwrap());
    assert_eq!(
        store.credential_metadata("a").unwrap().unwrap().last_error,
        None,
        "the stale write never reached the replacement's row"
    );

    // A committed credential clears whatever error was recorded against the slot it replaces.
    store
        .record_credential_error("a", (2, 1), "refresh rejected with status 503")
        .unwrap();
    store
        .commit_credentials("a", 2, 1, Some(1), None, &bundle("at-3"))
        .unwrap();
    assert_eq!(
        store.credential_metadata("a").unwrap().unwrap().last_error,
        None,
        "a fresh commit leaves no stale error behind"
    );
}

#[test]
fn an_error_of_the_earlier_sign_in_behind_a_re_pairing_writes_nothing() {
    let store = Store::open_in_memory(&StorageKey::generate(), wall()).unwrap();
    store.insert_account(&account("a")).unwrap();
    store
        .commit_pairing("a", 1, 1, None, &bundle("at-1"))
        .unwrap();
    let earlier = store.account("a").unwrap().unwrap().sign_in();
    // A disconnect and a pairing keep the incarnation, so the lifecycle generation alone tells the two sign-ins apart.
    let lifecycle = store.bump_lifecycle("a", StateCause::Operator).unwrap();
    store
        .commit_pairing("a", 1, lifecycle, None, &bundle("at-2"))
        .unwrap();
    let present = store.account("a").unwrap().unwrap().sign_in();

    assert!(!store
        .record_credential_error("a", earlier, "refresh rejected with status 401")
        .unwrap());
    assert_eq!(
        store.credential_metadata("a").unwrap().unwrap().last_error,
        None,
        "the earlier sign-in's error never reached the present credential"
    );
    assert!(store
        .record_credential_error("a", present, "refresh is waiting out a backoff")
        .unwrap());
    assert_eq!(
        store
            .credential_metadata("a")
            .unwrap()
            .unwrap()
            .last_error
            .as_deref(),
        Some("refresh is waiting out a backoff"),
        "the present sign-in's error lands"
    );
}
