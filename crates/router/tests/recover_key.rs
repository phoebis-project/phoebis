//! `phoebis recover-key` from the outside: the binary against a registry the test seals under one key, run under
//! another. It refuses a registry another process holds, a key file that opens the registry's canary, a missing
//! registry and an `--owner` it cannot hand a key to, seals the canary of a registry without one under a key file that
//! opens its sealed rows, generates a missing key file, prints what it discards and asks before it does, and leaves a
//! registry the new key opens with every secret gone and every account marked.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use phoebis_store::engine_state::BodyWrite;
use phoebis_store::{
    AccountKind, AccountRow, AccountState, ApiKeyRow, AttemptOutcome, CanaryRead,
    CompanionPermissions, CompanionSessionRow, EngineBatch, FactsKey, FactsKind, FactsRow,
    KeepaliveAgentRow, KeyFeatureAccounts, NewBundle, OutcomeWord, PoolRow, RefreshAttempt,
    RulesMode, Secret, SessionRowKey, StateCause, StorageKey, Store, StoreError,
};

/// The wall clock, for a case that reads no stamp.
fn wall() -> phoebis_store::Clock {
    std::sync::Arc::new(|| jiff::Timestamp::now().as_millisecond())
}

/// The key that sealed the registry, the one an operator lost.
const OLD_KEY: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
/// The replacement an operator wrote before the run.
const NEW_KEY: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

const FOLLOW_UPS: [&str; 3] = [
    "  re-enter the API-key secrets in the console",
    "  pair the OAuth accounts again in the console",
    "  rotate every downstream key",
];

/// The bootstrap file naming `storage.key` and `router.sqlite` in `dir`, neither of which it writes.
fn config_file(dir: &Path) -> PathBuf {
    config_naming(dir, &key_file(dir))
}

/// The bootstrap file naming `key` and `router.sqlite` in `dir`.
fn config_naming(dir: &Path, key: &Path) -> PathBuf {
    let yaml = format!(
        "admin:\n  listen: 127.0.0.1:0\n  secret_env: TEST_RECOVER_KEY_ADMIN\n\
         proxy:\n  listen: 127.0.0.1:0\n\
         storage:\n  encryption_key_file: {}\n  path: {}\n",
        key.display(),
        registry(dir).display()
    );
    let path = dir.join("config.yaml");
    std::fs::write(&path, yaml).unwrap();
    path
}

fn key_file(dir: &Path) -> PathBuf {
    dir.join("storage.key")
}

fn registry(dir: &Path) -> PathBuf {
    dir.join("router.sqlite")
}

fn key(hex: &str) -> StorageKey {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("key");
    std::fs::write(&path, hex).unwrap();
    StorageKey::from_file(&path).unwrap()
}

/// The admin secret's variable is removed rather than set: the recovery reads the file without the unit's
/// environment, as `check-config` and `backup` do.
fn phoebis() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_phoebis"));
    command
        .env_remove("TEST_RECOVER_KEY_ADMIN")
        .env_remove("PHOEBIS_CONFIG");
    command
}

/// The cases run on threads of one process, and a child that one case starts holds a copy of each descriptor of the
/// process until its exec closes it, the lock file of another case's store among them. Where that copy is the last one,
/// the kernel lets go of the lock only when the child returns to user space after its exec, which can come after
/// `spawn` returns, so a reopen of the registry in that window reads `Locked`. Each child start, each open of a
/// registry and each drop of an opened store holds this guard. A store is then still open when a child closes its copy,
/// and the store's own drop lets go of the lock.
static STARTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

const STARTS_POISONED: &str = "no start, open or drop panics while it holds the guard";

fn start(command: &mut Command) -> std::io::Result<Child> {
    let _guard = STARTS.lock().expect(STARTS_POISONED);
    command.spawn()
}

/// A store that `open` answered, which its drop closes behind `STARTS`.
struct Opened(Option<Store>);

impl std::ops::Deref for Opened {
    type Target = Store;

    fn deref(&self) -> &Store {
        self.0.as_ref().expect("only the drop takes the store")
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let _guard = STARTS.lock().expect(STARTS_POISONED);
        drop(self.0.take());
    }
}

fn open(registry: &Path, key: &StorageKey) -> Result<Opened, StoreError> {
    let _guard = STARTS.lock().expect(STARTS_POISONED);
    Store::open(registry, key, wall()).map(|store| Opened(Some(store)))
}

/// `phoebis recover-key <args> --config <config>` with `input` on its stdin.
fn recover_key(config: &Path, args: &[&str], input: &[u8]) -> Output {
    let mut child = start(
        phoebis()
            .arg("recover-key")
            .args(args)
            .arg("--config")
            .arg(config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // A run that refuses before its prompt never reads, so a closed pipe here is no failure of the test.
    let _ = stdin.write_all(input);
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn printed(out: &Output) -> String {
    format!(
        "exit {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn stdout_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The numbers among the words that the run printed, in order, so a case reads the count that a line carries apart
/// from the line's wording.
fn numbers(out: &Output) -> Vec<u64> {
    String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|word| word.parse().ok())
        .collect()
}

/// Neither stream carries a key, in its file's hex or otherwise.
fn assert_no_key(out: &Output, keys: &[&str]) {
    for key in keys {
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains(key)
                && !String::from_utf8_lossy(&out.stderr).contains(key),
            "a key was printed: {}",
            printed(out)
        );
    }
}

/// Seeded under a cause other than `operator`, so the cause the recovery writes shows in the read-back.
fn account(id: &str, kind: AccountKind) -> AccountRow {
    AccountRow {
        state_cause: match kind {
            AccountKind::ApiKey => StateCause::AuthFailed,
            AccountKind::Oauth => StateCause::Paired,
        },
        ..AccountRow::for_tests(id, kind)
    }
}

fn bundle() -> NewBundle {
    NewBundle {
        access_token: Secret::new("at-test-not-a-token"),
        refresh_token: Some(Secret::new("rt-test-not-a-token")),
        issued_at: 1_799_996_400_000,
        expires_at: 1_800_000_000_000,
        refresh_expires_at: None,
        scopes: "user:profile user:inference".into(),
    }
}

fn agent(agent_id: &str, body: Option<&[u8]>) -> KeepaliveAgentRow {
    KeepaliveAgentRow {
        key_id: "desktop".into(),
        key_generation: 1,
        session_id: "s-1".into(),
        agent_id: agent_id.into(),
        record_version: 1,
        payload: "{}".into(),
        body: body.map(<[u8]>::to_vec),
        body_write: body.map_or(BodyWrite::Keep, |body| {
            BodyWrite::Seal(body.to_vec().into())
        }),
        headers: "[]".into(),
        body_size: body.map_or(0, <[u8]>::len),
        dispatched_ms: None,
        fast: false,
        updated_at: 1_800_000_000_000,
    }
}

/// Seals a registry under `key`: two oauth accounts with their credential bundles, one with a refresh in flight and
/// one with a refresh resolved uncertain, an api_key account with its secret, and a saved session whose two agents
/// hold one recipe body between them. Answers the accounts as seeded.
fn seed(registry: &Path, key: &StorageKey) -> Vec<AccountRow> {
    let store = open(registry, key).unwrap();
    for (id, kind) in [
        ("claude-a", AccountKind::Oauth),
        ("claude-b", AccountKind::Oauth),
        ("console", AccountKind::ApiKey),
    ] {
        store.insert_account(&account(id, kind)).unwrap();
    }
    for id in ["claude-a", "claude-b"] {
        store
            .commit_credentials(id, 1, 1, None, None, &bundle())
            .unwrap();
        let attempt = open_attempt(&store, id);
        if id == "claude-b" {
            assert!(store
                .resolve_refresh_attempt(
                    attempt,
                    1,
                    AttemptOutcome::Uncertain {
                        cause: "the_token_endpoint_did_not_answer".into(),
                        detail: "the token endpoint did not answer".into()
                    }
                )
                .unwrap());
        }
    }
    store
        .set_api_key_secret("console", &Secret::new("sk-ant-api03-not-a-key"))
        .unwrap();
    store
        .save_engine_state(&EngineBatch {
            sessions: vec![CompanionSessionRow {
                key_id: "desktop".into(),
                key_generation: 1,
                session_id: "s-1".into(),
                record_version: 1,
                payload: "{}".into(),
                updated_at: 1_800_000_000_000,
            }],
            warming_agents: vec![
                agent("main", Some(b"the user's own prompt")),
                agent("helper", None),
            ],
            ..EngineBatch::default()
        })
        .unwrap();
    store.accounts().unwrap()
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

/// What `seed` sealed still opens under `key`, the canary among it.
fn assert_untouched(registry: &Path, key: &StorageKey) {
    assert_eq!(
        Store::read_canary(registry, key).unwrap(),
        CanaryRead::Matches
    );
    let store = open(registry, key).unwrap();
    assert!(store.credentials("claude-a").unwrap().is_some());
    assert!(store.api_key_secret("console").unwrap().is_some());
    let agents = store.load_engine_state().unwrap().warming_agents;
    assert_eq!(
        agents.iter().filter(|agent| agent.body.is_some()).count(),
        1
    );
}

/// The summary a recovery prints over what `seed` sealed, under `discards` and `marks`, one line per count.
fn seed_summary(discards: &str, marks: &str) -> Vec<String> {
    [
        discards,
        "  OAuth credential bundles: 2",
        "  API-key secrets: 1",
        "  keepalive recipe bodies: 1",
        "  companion fact sets: 0",
        marks,
        "  oauth accounts disconnected: 2",
        "  api_key accounts unpaired: 1",
        "  open refresh attempts failed: 2",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn summary_before() -> Vec<String> {
    seed_summary(
        "the recovery discards what the old key sealed:",
        "and marks the accounts:",
    )
}

fn summary_after() -> Vec<String> {
    seed_summary(
        "discarded what the old key sealed:",
        "and marked the accounts:",
    )
}

fn wrote_line(key: &Path) -> String {
    format!("wrote a new storage key to {} (mode 0600)", key.display())
}

/// Writes the registry's schema marker past the store, as a bad edit, a newer build or an older build would leave it.
fn set_schema_marker(registry: &Path, version: u32) {
    rusqlite::Connection::open(registry)
        .unwrap()
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [version.to_string()],
        )
        .unwrap();
}

/// Drops the registry's canary row through a connection of the case's own, the shape of a registry sealed before the
/// canary existed.
fn drop_canary(registry: &Path) {
    rusqlite::Connection::open(registry)
        .unwrap()
        .execute("DELETE FROM meta WHERE key = 'storage_key_canary'", [])
        .unwrap();
}

#[test]
fn the_recovery_refuses_a_registry_another_process_holds_and_writes_no_key() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    let held = open(&registry(dir.path()), &old).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    drop(held);
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    assert!(
        !key_file(dir.path()).exists(),
        "the lock refuses the run before the key file is generated"
    );
    assert_untouched(&registry(dir.path()), &old);
}

#[test]
fn a_key_file_that_opens_the_registrys_canary_is_refused_and_leaves_the_registry() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    std::fs::write(key_file(dir.path()), OLD_KEY).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    assert_no_key(&out, &[OLD_KEY]);
    assert_untouched(&registry(dir.path()), &old);
}

// Run without `--yes` on an empty input, which a prompt would read as a refusal, so exit 0 shows the run never asked.
#[test]
fn a_key_file_that_opens_the_rows_of_a_registry_without_a_canary_seals_one_without_the_prompt_and_discards_nothing(
) {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    let seeded = seed(&registry(dir.path()), &old);
    drop_canary(&registry(dir.path()));
    std::fs::write(key_file(dir.path()), OLD_KEY).unwrap();
    let out = recover_key(&config, &[], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    assert_eq!(
        numbers(&out),
        [4],
        "two credential bundles, an API-key secret and a recipe body open: {}",
        printed(&out)
    );
    assert_no_key(&out, &[OLD_KEY]);
    assert_untouched(&registry(dir.path()), &old);
    let store = open(&registry(dir.path()), &old).unwrap();
    assert!(
        store.credentials("claude-b").unwrap().is_some(),
        "the second bundle is kept as well"
    );
    assert_eq!(store.accounts().unwrap(), seeded, "no account was marked");
    // Released before the second run, which takes the registry's lock.
    drop(store);
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
}

#[test]
fn a_missing_registry_is_refused_and_nothing_is_created() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    assert!(!registry(dir.path()).exists());
    assert!(!key_file(dir.path()).exists());
    assert!(!dir.path().join("lock").exists());
}

#[test]
fn an_owner_the_run_cannot_hand_a_generated_key_to_is_refused_before_anything_is_written() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    // Off root the run needs root to hand the file over, and as root the user does not exist: either refuses.
    let out = recover_key(
        &config,
        &["--yes", "--owner", "phoebis-recover-key-no-such-user"],
        b"",
    );
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    let lines = stdout_lines(&out);
    assert!(
        lines.len() == 1 && lines[0].starts_with("--owner "),
        "{}",
        printed(&out)
    );
    assert!(!key_file(dir.path()).exists());
    assert_untouched(&registry(dir.path()), &old);
}

#[test]
fn a_missing_key_file_is_generated_at_0600_and_the_recovery_discards_every_sealed_row_under_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    let seeded = seed(&registry(dir.path()), &old);
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));

    let written = std::fs::read_to_string(key_file(dir.path())).unwrap();
    let hex = written
        .strip_suffix('\n')
        .expect("the key is written as one line");
    assert!(
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()),
        "{written:?}"
    );
    assert_eq!(
        std::fs::metadata(key_file(dir.path()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert_no_key(&out, &[hex, OLD_KEY]);
    let lines = stdout_lines(&out);
    assert!(
        lines.contains(&format!(
            "wrote a new storage key to {} (mode 0600)",
            key_file(dir.path()).display()
        )),
        "{}",
        printed(&out)
    );
    for counted in [
        "  OAuth credential bundles: 2",
        "  API-key secrets: 1",
        "  keepalive recipe bodies: 1",
        "  oauth accounts disconnected: 2",
        "  api_key accounts unpaired: 1",
        "  open refresh attempts failed: 2",
    ] {
        assert_eq!(
            lines.iter().filter(|line| *line == counted).count(),
            2,
            "{counted:?} before the run and after it: {}",
            printed(&out)
        );
    }
    assert!(
        lines.ends_with(&FOLLOW_UPS.map(str::to_owned)),
        "{}",
        printed(&out)
    );

    let new = StorageKey::from_file(&key_file(dir.path())).unwrap();
    assert_eq!(
        Store::read_canary(&registry(dir.path()), &new).unwrap(),
        CanaryRead::Matches,
        "the run sealed a canary under the new key"
    );
    assert!(matches!(
        open(&registry(dir.path()), &old),
        Err(StoreError::KeyMismatch { .. })
    ));
    let store = open(&registry(dir.path()), &new).unwrap();
    for id in ["claude-a", "claude-b"] {
        assert!(store.credentials(id).unwrap().is_none(), "{id}");
        let attempt = store.last_refresh_attempt(id, 1).unwrap().unwrap();
        assert!(attempt.resolved_at.is_some(), "{id}");
        assert_eq!(attempt.outcome, Some(OutcomeWord::Failed), "{id}");
        assert_eq!(attempt.detail.as_deref(), Some("disconnected"), "{id}");
        assert_eq!(
            store
                .refresh_histories(&[(id, 1)], 1)
                .unwrap()
                .remove(id)
                .unwrap()
                .attempts[0]
                .cause
                .as_deref(),
            Some("disconnected"),
            "{id}"
        );
    }
    assert!(store.api_key_secret("console").unwrap().is_none());
    let state = store.load_engine_state().unwrap();
    let (sessions, agents) = (state.sessions, state.warming_agents);
    assert_eq!(sessions.len(), 1, "the session row stays");
    assert_eq!(agents.len(), 2, "the agent rows stay");
    assert!(agents.iter().all(|agent| agent.body.is_none()));
    // The run stamps the wall clock, which no read answers, so its stamp is read beside the store.
    let raw = rusqlite::Connection::open(registry(dir.path())).unwrap();
    for before in seeded {
        assert_ne!(before.state_cause, StateCause::Operator, "{}", before.id);
        let updated_at: i64 = raw
            .query_row(
                "SELECT updated_at FROM accounts WHERE id = ?1",
                [&before.id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            store
                .account_extras_of(&before.id)
                .unwrap()
                .unwrap()
                .state_changed_at,
            updated_at,
            "the run dates the state it changes on {}",
            before.id
        );
        let after = store.account(&before.id).unwrap().unwrap();
        let expected = match before.kind {
            AccountKind::Oauth => AccountState::Disconnected,
            AccountKind::ApiKey => AccountState::Unpaired,
        };
        assert_eq!(after.state, expected, "{}", before.id);
        assert_eq!(after.state_cause, StateCause::Operator, "{}", before.id);
        assert_eq!(
            after.lifecycle_generation,
            before.lifecycle_generation + 1,
            "{}",
            before.id
        );
        assert_eq!(after.revision, before.revision + 1, "{}", before.id);
    }
}

#[test]
fn a_preparation_that_fails_leaves_the_sealed_rows_and_the_key_file() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    std::fs::write(key_file(dir.path()), NEW_KEY).unwrap();
    // A table under the name of the baseline's `session_memory_seen` index: the open admits the registry, and the
    // preparation's `CREATE INDEX IF NOT EXISTS` refuses the name, since SQLite checks the table namespace before the
    // index's `IF NOT EXISTS`.
    rusqlite::Connection::open(registry(dir.path()))
        .unwrap()
        .execute_batch("DROP INDEX session_memory_seen; CREATE TABLE session_memory_seen (x);")
        .unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    let lines = stdout_lines(&out);
    let summary = summary_before();
    assert_eq!(lines.len(), summary.len() + 1, "{}", printed(&out));
    assert_eq!(lines[..summary.len()], summary[..], "{}", printed(&out));
    assert!(
        lines[summary.len()].contains("there is already a table named session_memory_seen"),
        "the preparation failed on the planted name: {}",
        printed(&out)
    );
    assert_no_key(&out, &[OLD_KEY, NEW_KEY]);
    assert_eq!(
        std::fs::read_to_string(key_file(dir.path())).unwrap(),
        NEW_KEY,
        "the operator's key file stays"
    );
    // The open in `assert_untouched` creates the index again once the planted table is gone.
    rusqlite::Connection::open(registry(dir.path()))
        .unwrap()
        .execute_batch("DROP TABLE session_memory_seen;")
        .unwrap();
    assert_untouched(&registry(dir.path()), &old);
}

#[test]
fn a_registry_from_a_newer_build_is_refused_at_the_open_before_the_key_file_and_keeps_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let lock = dir.path().join("lock");
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    std::fs::remove_file(&lock).unwrap();
    set_schema_marker(&registry(dir.path()), phoebis_store::SCHEMA_VERSION + 1);
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    let lines = stdout_lines(&out);
    assert!(
        lines.len() == 1
            && lines[0].starts_with(&format!(
                "opening the registry at {}: ",
                registry(dir.path()).display()
            )),
        "{}",
        printed(&out)
    );
    assert_no_key(&out, &[OLD_KEY]);
    assert!(!key_file(dir.path()).exists(), "{}", printed(&out));
    assert!(
        lock.exists(),
        "the refused open keeps the lock file it created: {}",
        printed(&out)
    );
    set_schema_marker(&registry(dir.path()), phoebis_store::SCHEMA_VERSION);
    assert_untouched(&registry(dir.path()), &old);
}

#[test]
fn the_prompt_takes_yes_alone_and_anything_else_exits_2_with_the_registry_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    std::fs::write(key_file(dir.path()), NEW_KEY).unwrap();
    for answer in [&b"y\n"[..], &b"no\n"[..], &b"YES\n"[..], &b""[..]] {
        let out = recover_key(&config, &[], answer);
        assert_eq!(out.status.code(), Some(2), "{answer:?}: {}", printed(&out));
        let lines = stdout_lines(&out);
        assert!(
            lines.contains(&"  OAuth credential bundles: 2".to_owned()),
            "the summary comes before the prompt: {}",
            printed(&out)
        );
        assert!(
            String::from_utf8_lossy(&out.stdout).contains("type yes to discard them: "),
            "{}",
            printed(&out)
        );
        // A piped answer is not echoed, so the line can share the prompt's line.
        assert!(
            lines
                .last()
                .is_some_and(|line| line.ends_with("the registry was not changed")),
            "{}",
            printed(&out)
        );
        assert_no_key(&out, &[OLD_KEY, NEW_KEY]);
        assert_untouched(&registry(dir.path()), &old);
    }
    let out = recover_key(&config, &[], b"yes\n");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    assert!(
        stdout_lines(&out).ends_with(&FOLLOW_UPS.map(str::to_owned)),
        "{}",
        printed(&out)
    );
    assert_no_key(&out, &[OLD_KEY, NEW_KEY]);
    assert_eq!(
        Store::read_canary(&registry(dir.path()), &key(NEW_KEY)).unwrap(),
        CanaryRead::Matches
    );
}

#[test]
fn a_declined_run_on_a_registry_without_a_key_file_writes_no_key_and_keeps_the_lock_it_created() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let lock = dir.path().join("lock");
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    // A registry restored onto a new host comes without the lock file the service's own open leaves beside it.
    std::fs::remove_file(&lock).unwrap();
    let out = recover_key(&config, &[], b"no\n");
    assert_eq!(out.status.code(), Some(2), "{}", printed(&out));
    let mut expected = summary_before();
    // A piped answer is not echoed, so the line shares the prompt's line.
    expected.push("type yes to discard them: the registry was not changed".to_owned());
    assert_eq!(stdout_lines(&out), expected, "{}", printed(&out));
    assert!(!key_file(dir.path()).exists(), "{}", printed(&out));
    assert!(lock.exists(), "{}", printed(&out));
    assert_no_key(&out, &[OLD_KEY]);
    // The key the run generated stayed in memory, so its hex is unknown here: stdout is pinned whole above, and
    // stderr carries nothing.
    assert!(out.stderr.is_empty(), "{}", printed(&out));
    assert_untouched(&registry(dir.path()), &old);
}

#[test]
fn a_start_that_opened_the_lock_file_before_a_declined_run_exited_still_shuts_out_the_next_start() {
    use std::io::Read;
    use std::os::fd::AsRawFd;

    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let lock = dir.path().join("lock");
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    // A registry restored onto a new host comes without the lock file the service's own open leaves beside it.
    std::fs::remove_file(&lock).unwrap();
    let mut child = start(
        phoebis()
            .arg("recover-key")
            .arg("--config")
            .arg(&config)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
    )
    .unwrap();
    let mut stdout = child.stdout.take().unwrap();
    let mut shown = Vec::new();
    let mut chunk = [0u8; 4096];
    while !String::from_utf8_lossy(&shown).contains("type yes to discard them: ") {
        let read = stdout.read(&mut chunk).unwrap();
        assert!(
            read > 0,
            "the run ended before its prompt: {}",
            String::from_utf8_lossy(&shown)
        );
        shown.extend_from_slice(&chunk[..read]);
    }
    // A start that opened the lock file while the run held it, and takes the lock once the run has exited.
    let first = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock)
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"no\n").unwrap();
    drop(stdin);
    stdout.read_to_end(&mut shown).unwrap();
    assert_eq!(
        child.wait().unwrap().code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&shown)
    );
    assert_eq!(
        unsafe { libc::flock(first.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0,
        "the first start takes the lock the run released"
    );
    assert!(
        matches!(open(&registry(dir.path()), &old), Err(StoreError::Locked)),
        "a second start opens the file the first one holds and is refused"
    );
    assert!(lock.exists(), "{}", String::from_utf8_lossy(&shown));
}

#[test]
fn a_run_under_yes_writes_the_key_file_after_the_summary_and_keeps_it_with_the_lock_it_created() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let lock = dir.path().join("lock");
    seed(&registry(dir.path()), &key(OLD_KEY));
    std::fs::remove_file(&lock).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    let mut expected = summary_before();
    expected.push(wrote_line(&key_file(dir.path())));
    expected.extend(summary_after());
    expected.push(format!(
        "sealed a new canary under the key at {}",
        key_file(dir.path()).display()
    ));
    expected.push("start the service, then:".to_owned());
    expected.extend(FOLLOW_UPS.map(str::to_owned));
    assert_eq!(stdout_lines(&out), expected, "{}", printed(&out));
    let written = std::fs::read_to_string(key_file(dir.path())).unwrap();
    assert_no_key(&out, &[written.trim_end(), OLD_KEY]);
    assert!(
        lock.exists(),
        "the service's next start opens the lock: {}",
        printed(&out)
    );
    assert_eq!(
        Store::read_canary(
            &registry(dir.path()),
            &StorageKey::from_file(&key_file(dir.path())).unwrap()
        )
        .unwrap(),
        CanaryRead::Matches
    );
}

#[test]
fn a_discard_that_does_not_land_removes_the_key_file_and_its_directory_and_keeps_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");
    let generated = keys.join("storage.key");
    let lock = dir.path().join("lock");
    let config = config_naming(dir.path(), &generated);
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    std::fs::remove_file(&lock).unwrap();
    // SQLite locks the whole database, so a write transaction held from a second connection outlasts the discard's
    // busy timeout, while the preparation of a registry at the current version writes nothing and lands.
    let writer = rusqlite::Connection::open(registry(dir.path())).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    drop(writer);
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    let lines = stdout_lines(&out);
    let mut expected = summary_before();
    expected.push(wrote_line(&generated));
    assert_eq!(lines.len(), expected.len() + 2, "{}", printed(&out));
    assert_eq!(lines[..expected.len()], expected[..], "{}", printed(&out));
    assert_eq!(
        lines[expected.len() + 1],
        format!(
            "removed the key file {} this run created",
            generated.display()
        ),
        "{}",
        printed(&out)
    );
    assert!(!generated.exists(), "{}", printed(&out));
    assert!(!keys.exists(), "{}", printed(&out));
    assert!(lock.exists(), "{}", printed(&out));
    assert_no_key(&out, &[OLD_KEY]);
    // The key file the run wrote is gone, so its hex is unknown here: stdout is pinned above up to the error, and
    // stderr carries nothing.
    assert!(out.stderr.is_empty(), "{}", printed(&out));
    assert_untouched(&registry(dir.path()), &old);
}

/// The uid and the primary gid of `nobody`.
fn nobody() -> (u32, u32) {
    let entry = unsafe { libc::getpwnam(c"nobody".as_ptr()) };
    assert!(!entry.is_null(), "this host has no user nobody");
    unsafe { ((*entry).pw_uid, (*entry).pw_gid) }
}

#[test]
#[ignore = "needs uid 0, so the root step of the Tests workflow runs it"]
fn a_root_run_hands_the_owner_the_key_file_the_directory_and_the_lock_it_created() {
    use std::os::unix::fs::MetadataExt;

    assert_eq!(unsafe { libc::geteuid() }, 0, "run this test as root");
    let (uid, gid) = nobody();
    let dir = tempfile::tempdir().unwrap();
    let keys = dir.path().join("keys");
    let generated = keys.join("storage.key");
    let lock = dir.path().join("lock");
    let config = config_naming(dir.path(), &generated);
    seed(&registry(dir.path()), &key(OLD_KEY));
    // A registry restored onto a new host comes without the lock file the service's own open leaves beside it.
    std::fs::remove_file(&lock).unwrap();
    let out = recover_key(&config, &["--yes", "--owner", "nobody"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    for path in [&keys, &generated, &lock] {
        let metadata = std::fs::symlink_metadata(path).unwrap();
        assert_eq!(
            (metadata.uid(), metadata.gid()),
            (uid, gid),
            "{}",
            path.display()
        );
    }
    assert_eq!(
        std::fs::metadata(registry(dir.path())).unwrap().uid(),
        0,
        "the registry keeps the owner it had"
    );
}

#[test]
#[ignore = "needs uid 0, so the root step of the Tests workflow runs it"]
fn a_root_run_the_open_refuses_leaves_the_owner_the_lock_file_it_created() {
    use std::os::unix::fs::MetadataExt;

    assert_eq!(unsafe { libc::geteuid() }, 0, "run this test as root");
    let (uid, gid) = nobody();
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let lock = dir.path().join("lock");
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    // A registry restored onto a new host comes without the lock file the service's own open leaves beside it.
    std::fs::remove_file(&lock).unwrap();
    set_schema_marker(&registry(dir.path()), phoebis_store::SCHEMA_VERSION + 1);
    let out = recover_key(&config, &["--yes", "--owner", "nobody"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    let metadata = std::fs::symlink_metadata(&lock).unwrap();
    assert_eq!(
        (metadata.uid(), metadata.gid()),
        (uid, gid),
        "the service's user can open the lock the refused run kept: {}",
        printed(&out)
    );
    set_schema_marker(&registry(dir.path()), phoebis_store::SCHEMA_VERSION);
    assert_untouched(&registry(dir.path()), &old);
}

/// The registry's canary as `sqlite3` would leave it after a bad edit: still base64, opened by no key. Answers the
/// value it replaced, the copy a backup holds.
fn corrupt_canary(registry: &Path) -> String {
    let conn = rusqlite::Connection::open(registry).unwrap();
    let value: String = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'storage_key_canary'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    conn.execute(
        "UPDATE meta SET value = ?1 WHERE key = 'storage_key_canary'",
        ["A".repeat(value.len())],
    )
    .unwrap();
    value
}

fn restore_canary(registry: &Path, value: &str) {
    rusqlite::Connection::open(registry)
        .unwrap()
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'storage_key_canary'",
            [value],
        )
        .unwrap();
}

#[test]
fn a_corrupt_canary_over_rows_the_key_still_opens_is_refused_with_their_count_and_discards_nothing()
{
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    seed(&registry(dir.path()), &old);
    let canary = corrupt_canary(&registry(dir.path()));
    std::fs::write(key_file(dir.path()), OLD_KEY).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    assert_eq!(
        numbers(&out),
        [4],
        "two credential bundles, an API-key secret and a recipe body open: {}",
        printed(&out)
    );
    assert_no_key(&out, &[OLD_KEY]);
    restore_canary(&registry(dir.path()), &canary);
    assert_untouched(&registry(dir.path()), &old);
}

#[test]
fn a_registry_without_a_canary_whose_one_readable_row_follows_32_unreadable_ones_gets_a_canary_the_next_start_opens(
) {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    let store = open(&registry(dir.path()), &old).unwrap();
    for index in 0..33 {
        let id = format!("claude-{index:02}");
        store
            .insert_account(&account(&id, AccountKind::Oauth))
            .unwrap();
        store
            .commit_credentials(&id, 1, 1, None, None, &bundle())
            .unwrap();
    }
    drop(store);
    drop_canary(&registry(dir.path()));
    rusqlite::Connection::open(registry(dir.path()))
        .unwrap()
        .execute(
            "UPDATE credentials SET sealed = zeroblob(length(sealed)) \
             WHERE rowid IN (SELECT rowid FROM credentials ORDER BY rowid LIMIT 32)",
            [],
        )
        .unwrap();
    assert!(
        matches!(
            open(&registry(dir.path()), &old),
            Err(StoreError::KeyMismatch { .. })
        ),
        "the bounded proof refuses the right key at the start"
    );
    std::fs::write(key_file(dir.path()), OLD_KEY).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    assert_eq!(numbers(&out), [1], "{}", printed(&out));
    let left: i64 = rusqlite::Connection::open(registry(dir.path()))
        .unwrap()
        .query_row("SELECT COUNT(*) FROM credentials", [], |row| row.get(0))
        .unwrap();
    assert_eq!(left, 33, "nothing was discarded");
    assert_eq!(
        Store::read_canary(&registry(dir.path()), &old).unwrap(),
        CanaryRead::Matches
    );
    assert!(
        open(&registry(dir.path()), &old).is_ok(),
        "the start the bounded proof refused passes through the canary"
    );
}

#[test]
fn a_registry_whose_only_sealed_rows_are_recipe_bodies_is_judged_by_them() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let old = key(OLD_KEY);
    let store = open(&registry(dir.path()), &old).unwrap();
    store
        .save_engine_state(&EngineBatch {
            sessions: vec![CompanionSessionRow {
                key_id: "desktop".into(),
                key_generation: 1,
                session_id: "s-1".into(),
                record_version: 1,
                payload: "{}".into(),
                updated_at: 1_800_000_000_000,
            }],
            warming_agents: vec![agent("main", Some(b"the user's own prompt"))],
            ..EngineBatch::default()
        })
        .unwrap();
    drop(store);
    drop_canary(&registry(dir.path()));
    std::fs::write(key_file(dir.path()), OLD_KEY).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    assert_eq!(
        numbers(&out),
        [1],
        "the body opens under the key: {}",
        printed(&out)
    );
    std::fs::write(key_file(dir.path()), NEW_KEY).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    assert!(
        stdout_lines(&out).contains(&"  keepalive recipe bodies: 1".to_owned()),
        "a key the body does not open discards it: {}",
        printed(&out)
    );
    let store = open(&registry(dir.path()), &key(NEW_KEY)).unwrap();
    let agents = store.load_engine_state().unwrap().warming_agents;
    assert!(agents.iter().all(|agent| agent.body.is_none()));
}

/// One stored set of reported facts, the title of the session `s-1` under the key `desktop`, which it inserts with
/// its pool. A key's row holds a digest of its secret and no sealed value, so the set is the one sealed row it adds.
/// Answers the session as `load_companion_facts` names it.
fn store_a_fact_set(store: &Store) -> SessionRowKey {
    store.insert_pool(&PoolRow::new("main"), "test").unwrap();
    let generation = store
        .insert_api_key(
            &ApiKeyRow {
                id: "desktop".into(),
                label: "desktop".into(),
                notes: None,
                pool_id: "main".into(),
                enabled: true,
                revoked_at: None,
                expires_at: None,
                model_rules: Vec::new(),
                model_rules_mode: RulesMode::Extend,
                long_context_twins: true,
                companion_permissions: CompanionPermissions::default(),
                body_capture_hours: None,
                secret_digest: store.api_key_digest("phoebis-desktop").to_vec(),
                prefix: phoebis_store::key_prefix("phoebis-desktop"),
                incarnation: 1,
                created_at: 1,
                updated_at: 0,
                rotated_at: None,
                last_used_at: None,
                retired_secret_last_used_at: None,
                feature_accounts: KeyFeatureAccounts::default(),
            },
            "test",
        )
        .unwrap()
        .created_at;
    store
        .save_engine_state(&EngineBatch {
            facts: vec![FactsRow {
                key: FactsKey {
                    session: SessionRowKey {
                        key_id: "desktop".into(),
                        key_generation: generation,
                        session_id: "s-1".into(),
                    },
                    kind: FactsKind::Title,
                    agent_id: String::new(),
                },
                record_version: 1,
                value: br#"{"title":"Sort the lantern parts"}"#.to_vec(),
                seen_at: 1_800_000_000_000,
            }],
            ..EngineBatch::default()
        })
        .unwrap();
    SessionRowKey {
        key_id: "desktop".into(),
        key_generation: generation,
        session_id: "s-1".into(),
    }
}

// The canary leaves by the statement of the operations page's hand sequence, through a connection of the case's own.
#[test]
fn a_registry_whose_only_sealed_row_is_a_stored_fact_set_refuses_a_second_key() {
    let dir = tempfile::tempdir().unwrap();
    let old = key(OLD_KEY);
    store_a_fact_set(&open(&registry(dir.path()), &old).unwrap());
    drop_canary(&registry(dir.path()));
    assert!(
        matches!(
            open(&registry(dir.path()), &key(NEW_KEY)),
            Err(StoreError::KeyMismatch { .. })
        ),
        "a key the stored set does not open is refused rather than sealing a canary"
    );
    assert!(
        open(&registry(dir.path()), &old).is_ok(),
        "the key the set opens under passes"
    );
}

#[test]
fn a_recovery_counts_a_stored_fact_set_and_leaves_no_row_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    let session = store_a_fact_set(&open(&registry(dir.path()), &key(OLD_KEY)).unwrap());
    std::fs::write(key_file(dir.path()), NEW_KEY).unwrap();
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    assert!(
        stdout_lines(&out).contains(&"  companion fact sets: 1".to_owned()),
        "the summary counts the set: {}",
        printed(&out)
    );
    let store = open(&registry(dir.path()), &key(NEW_KEY)).unwrap();
    assert!(
        store.load_companion_facts(&[session]).unwrap().is_empty(),
        "no row that the new key cannot open stays"
    );
}

/// Takes the three tables that step 11 creates with no `IF NOT EXISTS` out of a registry that `seed` left, and marks
/// it at version 10, through connections of the case's own, so the recovery's preparation runs step 11 and the steps
/// above it. The seed's sealed recipe body stays.
fn mark_below_step_11(registry: &Path) {
    rusqlite::Connection::open(registry)
        .unwrap()
        .execute_batch(
            "DROP TABLE companion_facts; DROP TABLE companion_sessions; DROP TABLE companion_agents;",
        )
        .unwrap();
    set_schema_marker(registry, 10);
}

#[test]
fn the_receipt_of_a_registry_below_version_11_names_its_recipe_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    seed(&registry(dir.path()), &key(OLD_KEY));
    std::fs::write(key_file(dir.path()), NEW_KEY).unwrap();
    // Step 12 adds the column, step 13 the affinity's, step 14 the pins' two and step 15 the account's, so a registry
    // that version 10 wrote holds none of them. Step 16 puts the bind's columns in place of the flag on the pins and on
    // the lapsed agents' records and adds `cold_at` and `auxiliary_only` to the records, so such a registry holds the
    // flag and none of those columns. Step 17 adds the pins' `keepalive_stopped`, and step 18 puts the pools'
    // `protect_fable_allowance` in the place of `fable_reservation_shedding`.
    rusqlite::Connection::open(registry(dir.path()))
        .unwrap()
        .execute_batch(
            "ALTER TABLE pools DROP COLUMN protect_fable_allowance;
             ALTER TABLE pools ADD COLUMN fable_reservation_shedding INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE pins DROP COLUMN keepalive_stopped;
             ALTER TABLE thinking_bindings DROP COLUMN reason;
             ALTER TABLE affinity DROP COLUMN static_hash;
             ALTER TABLE pins DROP COLUMN parent_agent_id;
             ALTER TABLE pins DROP COLUMN marker;
             ALTER TABLE accounts DROP COLUMN state_detail;
             ALTER TABLE pins DROP COLUMN bind_class;
             ALTER TABLE pins DROP COLUMN bind_cause;
             ALTER TABLE pins DROP COLUMN bind_block_type;
             ALTER TABLE pins DROP COLUMN bind_message_index;
             ALTER TABLE pins DROP COLUMN bind_since;
             ALTER TABLE pins DROP COLUMN bind_request_id;
             ALTER TABLE lapsed_agents DROP COLUMN bind_class;
             ALTER TABLE lapsed_agents DROP COLUMN bind_cause;
             ALTER TABLE lapsed_agents DROP COLUMN bind_block_type;
             ALTER TABLE lapsed_agents DROP COLUMN bind_message_index;
             ALTER TABLE lapsed_agents DROP COLUMN bind_since;
             ALTER TABLE lapsed_agents DROP COLUMN bind_request_id;
             ALTER TABLE lapsed_agents DROP COLUMN cold_at;
             ALTER TABLE lapsed_agents DROP COLUMN auxiliary_only;
             ALTER TABLE pins ADD COLUMN account_bound INTEGER NOT NULL DEFAULT 0;
             ALTER TABLE lapsed_agents ADD COLUMN account_bound INTEGER NOT NULL DEFAULT 0;",
        )
        .unwrap();
    mark_below_step_11(&registry(dir.path()));
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(0), "{}", printed(&out));
    let lines = stdout_lines(&out);
    let receipt = summary_after();
    let heading = lines
        .iter()
        .position(|line| *line == receipt[0])
        .unwrap_or_else(|| panic!("no receipt: {}", printed(&out)));
    assert_eq!(
        lines[heading..heading + receipt.len()],
        receipt[..],
        "the receipt names the recipe body that the summary counted ahead of step 11's delete: {}",
        printed(&out)
    );
}

#[test]
fn a_preparation_that_fails_behind_a_landed_step_names_the_version_that_the_step_left() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_file(dir.path());
    seed(&registry(dir.path()), &key(OLD_KEY));
    std::fs::write(key_file(dir.path()), NEW_KEY).unwrap();
    // `reason` stays, so the preparation lands step 11 and fails at step 12 on a column already there.
    mark_below_step_11(&registry(dir.path()));
    let out = recover_key(&config, &["--yes"], b"");
    assert_eq!(out.status.code(), Some(1), "{}", printed(&out));
    assert!(
        stdout_lines(&out)
            .last()
            .is_some_and(|line| line.contains("schema version 11")),
        "{}",
        printed(&out)
    );
    // Read beside the store, since its open would run the preparation again.
    let bodies: i64 = rusqlite::Connection::open(registry(dir.path()))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM keepalive_agents WHERE body_sealed IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        bodies,
        0,
        "step 11's delete landed ahead of the failure: {}",
        printed(&out)
    );
}
