//! The seed of the pinned plans under statistics shaped like a live file's: one key holding nearly every row, many
//! sessions holding few, a few accounts. A statement whose plan a test pins without statistics also has a case in the
//! test module of its own file, which plans on a copy of the file seeded here, so a plan the statistics move is caught
//! before a live file moves it, with the exceptions below. The held series read of `query.rs` and the readings read of
//! `reconcile.rs` keep their plan tests on an unanalyzed file alone, so no case here catches a plan the statistics move
//! for either. The session identities read, the top sessions read and the extra usage reads are exceptions too: each
//! of their table references names its index, seeks the primary key on its leading column or reads by rowid, so no
//! statistics move their plans. Each keeps its own test in `query.rs`, and the session identities test's planted
//! statistics catch a dropped hint. The session attempts read names its index too and keeps its case on the seeded
//! file, since its read under a named key is the one a dropped hint fails. The routing log's event page under an
//! Account filter is an exception as well: each event of the seeded file is a move, so the kind's index matches the
//! whole table here, and its test in `query.rs` reads the plan a second time under planted statistics of a live
//! file's shape.
//!
//! The file is seeded and analyzed once per process and each test opens its own copy of the bytes, since the seed is
//! most of a second's writes and every test reads the same file. A copy per test keeps the tests independent of each
//! other's reads and opens.

use std::sync::{Arc, OnceLock};

use phoebis_store::AccountKind;
use rusqlite::params;

use crate::db::{begin_write, insert_decision_in, ANALYSIS_LIMIT};
use crate::record::{
    AttemptRecord, BodyRecord, DecisionRow, EventRecord, ExtraUsageSampleRecord,
    GuardrailMatchRecord, QuotaSampleRecord, RequestRecord, SampleSource,
};
use crate::LedgerDb;

/// 2026-01-01 00:00 UTC in milliseconds, the first request's arrival.
pub(crate) const FROM: i64 = 1_767_225_600_000;
const DAY: i64 = 86_400_000;
pub(crate) const TO: i64 = FROM + DAY;
const REQUESTS: i64 = 2_000;
/// The generation every seeded key carries, which a live key's selector resolves to.
pub(crate) const KEY_GENERATION: i64 = 1;
const ACCOUNTS: [&str; 3] = ["a1", "a2", "a3"];
const POOLS: [&str; 2] = ["p1", "p2"];
const MODEL: &str = "claude-sonnet-5";

/// The hours of the seeded day in seconds, as the rollup reads bind them.
pub(crate) const FROM_HOUR: i64 = FROM / 1_000;
pub(crate) const TO_HOUR: i64 = TO / 1_000;

/// The purge's cutoff and slice size.
pub(crate) const PURGE_BINDS: (i64, i64) = (TO, 1_000);

/// `sqlite_stat1`'s rows as (`tbl`, `idx`, `stat`), ordered by all three.
type Statistics = Vec<(String, Option<String>, String)>;

/// The seeded and analyzed file's bytes beside the statistics the analysis wrote. The initializer's directory goes
/// when it returns or unwinds, so the shared seed leaves nothing behind.
static SEEDED: OnceLock<(Vec<u8>, Statistics)> = OnceLock::new();

/// A ledger of its own on a copy of the seeded file. Its `sqlite_stat1` rows, read through a pooled reader, must equal
/// the seed's: that proves the copy carries the seed's statistics in full and that the reader the tests plan on sees
/// them, so no test plans on an unanalyzed file.
pub(crate) fn seeded() -> (tempfile::TempDir, Arc<LedgerDb>) {
    let (bytes, analyzed_statistics) = SEEDED.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ledger.sqlite");
        let db = LedgerDb::open(&path).unwrap();
        seed(&db);
        analyzed(&db);
        let kept = statistics(&db);
        // A copy carries the main file alone, so every page the seed wrote leaves the WAL first.
        let busy: i64 = db
            .write(|c| Ok(c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?))
            .unwrap();
        assert_eq!(busy, 0, "the checkpoint moved every page into the file");
        drop(db);
        (std::fs::read(&path).unwrap(), kept)
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ledger.sqlite");
    std::fs::write(&path, bytes).unwrap();
    let db = Arc::new(LedgerDb::open(&path).unwrap());
    assert_eq!(
        &statistics(&db),
        analyzed_statistics,
        "the copy's statistics, read through a pooled reader, differ from the seed's"
    );
    (dir, db)
}

/// `sqlite_stat1` through a pooled reader.
fn statistics(db: &LedgerDb) -> Statistics {
    db.read_blocking(|c| Ok(crate::db::stat1_rows(c)?)).unwrap()
}

/// 2,000 requests over 400 sessions of five, 1,990 of them under the key `main` and one under each of ten other
/// keys, their attempts over three accounts, under two pools, with a decision per request, a `pin_migrated` event
/// per ten requests, a captured body per ten requests with its expiry spread as the arrivals are, a guardrail row per
/// hundred, and a day of quota and extra-usage samples for the three accounts.
fn seed(db: &LedgerDb) {
    // Parsed once, since `insert_request` parses the shipped list on every call and the seed lands 2,000 requests.
    let prices = crate::test_tables::api_prices();
    let template = decision();
    let mut decisions = Vec::new();
    for i in 0..REQUESTS {
        let id = format!("r{i:04}");
        let received_at = FROM + i * 40_000;
        let key = if i < 1_990 {
            "main".to_string()
        } else {
            format!("k{}", i - 1_990)
        };
        let session = format!("s{:03}", i / 5);
        let account = ACCOUNTS[(i % 3) as usize];
        let pool = POOLS[(i % 2) as usize];
        let captured = i % 10 == 0;
        let request = RequestRecord {
            id: id.clone(),
            received_at,
            finished_at: Some(received_at + 1_000),
            key_id: Some(key.clone()),
            key_generation: KEY_GENERATION,
            pool_id: Some(pool.into()),
            session_id: Some(session.clone()),
            agent_id: Some("main".into()),
            model: MODEL.into(),
            canonical_model: MODEL.into(),
            stream: true,
            kind: "inference".into(),
            origin: "client".into(),
            status: Some(200),
            outcome: "succeeded".into(),
            attempts: 1,
            bodies_captured: captured,
            guardrails: if i % 100 == 0 {
                vec![GuardrailMatchRecord {
                    guardrail_id: "g1".into(),
                    position: 0,
                    blocked: true,
                }]
            } else {
                Vec::new()
            },
            ..RequestRecord::default()
        };
        let attempt = AttemptRecord {
            request_id: id.clone(),
            attempt: 1,
            account_id: account.into(),
            account_kind: AccountKind::Oauth,
            started_at: received_at + 10,
            finished_at: Some(received_at + 900),
            upstream_status: Some(200),
            outcome: "succeeded".into(),
            input_tokens: Some(100),
            output_tokens: Some(10),
            ..AttemptRecord::default()
        };
        let body = captured.then(|| BodyRecord {
            request_id: id.clone(),
            request_body: b"{}".to_vec(),
            response_body: Some(b"{}".to_vec()),
            request_len_seen: 2,
            response_len_seen: 2,
            expires_at: received_at + 7 * DAY,
        });
        db.insert_request_at(&request, &[attempt], body.as_ref(), &prices)
            .unwrap();
        if i % 10 == 0 {
            db.insert_event(&EventRecord {
                at: received_at + 1,
                kind: "pin_migrated".into(),
                account_id: Some(account.into()),
                key_id: Some(key.clone()),
                session_id: Some(session.clone()),
                pool_id: Some(pool.into()),
                request_id: Some(id.clone()),
                ..EventRecord::default()
            })
            .unwrap();
        }
        decisions.push(DecisionRow {
            request_id: id,
            seq: 1,
            attempt: 1,
            at: received_at,
            kind: "placed".into(),
            probe: false,
            key_id: Some(key),
            pool_id: Some(pool.into()),
            account_id: Some(account.into()),
            from_account_id: None,
            session_id: Some(session),
            agent_id: Some("main".into()),
            model: Some(MODEL.into()),
            ..template.clone()
        });
    }
    db.write(|conn| {
        let tx = begin_write(conn)?;
        for row in &decisions {
            insert_decision_in(&tx, row, "{}", &[])?;
        }
        tx.commit()?;
        Ok(())
    })
    .unwrap();
    for account in ACCOUNTS {
        for bucket in (FROM / 1_000..TO / 1_000).step_by(300) {
            let quota = ["five_hour", "seven_day"].map(|window| QuotaSampleRecord {
                account_id: account.into(),
                bucket,
                window: window.into(),
                utilization: Some(0.5),
                reset_at: Some(bucket + 3_600),
                source: SampleSource::Poll,
                observed_at: bucket * 1_000,
            });
            let extra = ExtraUsageSampleRecord {
                account_id: account.into(),
                bucket,
                is_enabled: true,
                utilization: Some(0.1),
                source: SampleSource::Poll,
                ..ExtraUsageSampleRecord::default()
            };
            db.insert_samples(&quota, Some(&extra)).unwrap();
        }
    }
}

/// A decision row whose record and summary the seed's rows share. The plans read the columns alone, which each seeded
/// row sets for itself.
fn decision() -> DecisionRow {
    use phoebis_routing::{
        ClientClass, DecisionRecord, RefusalFacts, RefusedRequest, RegistrySnapshot,
    };
    let snapshot =
        RegistrySnapshot::from_load(phoebis_store::RegistryLoad::default(), [0; 32], 0, 1);
    let (record, summary) = DecisionRecord::refused(
        &RefusedRequest {
            request_id: "r".into(),
            attempt: 1,
            seq: 1,
            at: FROM,
            key_id: "main".into(),
            key_generation: KEY_GENERATION,
            agent_id: "main".into(),
            parent_agent_id: None,
            session_id: None,
            request_class: None,
            canonical_model: MODEL.into(),
            lane: Default::default(),
            flags: Default::default(),
            chain: Default::default(),
            attempted: Vec::new(),
            holds: Vec::new(),
            client: ClientClass::ClaudeCode,
            client_version: None,
        },
        &snapshot,
        &RefusalFacts {
            kind: "key",
            code: "unknown",
            reason: "the key is unknown".into(),
        },
    );
    DecisionRow::of(summary, record, FROM)
}

/// `PRAGMA analysis_limit` at `ANALYSIS_LIMIT` and `ANALYZE` on the purger connection, the open's limit. Before it
/// returns it proves the readers see the new rows through two control plans of `CONTROL_SQL`: planted statistics that
/// favor the key index, explained through a reader, then the analysis, then the same statement explained again, and
/// the two plans differ, the second naming `requests_session`. Each control follows a bump of the pool's statistics
/// generation through `debug_bump_statistics_generation`: a pooled reader loads its schema and `sqlite_stat1` at its
/// open, where the `cache_size` pragma loads the schema, and a re-analysis of a table that has statistics moves no
/// schema cookie, so without the bump a control would plan on the statistics its reader loaded at its open. The plan
/// cases that call `seeded` need no bump, since each plans on a fresh ledger over a copy of the analyzed file, whose
/// readers load the seeded statistics at their open.
fn analyzed(db: &LedgerDb) {
    db.purge(|c| {
        c.execute("DELETE FROM sqlite_stat1", [])?;
        c.execute(
            "INSERT INTO sqlite_stat1 (tbl, idx, stat) VALUES \
             ('requests', 'requests_key', '2000 1 1'), ('requests', 'requests_session', '2000 1000 1')",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    db.debug_bump_statistics_generation();
    let planted = plan(db, CONTROL_SQL, params!["main", "s007"]);
    assert!(
        seeks(&planted, "requests_key", &["key_id=?"]),
        "the planted statistics reach a pooled reader: {planted:?}"
    );
    db.purge(|c| {
        c.pragma_update(None, "analysis_limit", ANALYSIS_LIMIT)?;
        c.execute_batch("ANALYZE")?;
        Ok(())
    })
    .unwrap();
    db.debug_bump_statistics_generation();
    let analyzed = plan(db, CONTROL_SQL, params!["main", "s007"]);
    assert!(
        seeks(&analyzed, "requests_session", &["session_id=?"]) && analyzed != planted,
        "the seeded statistics reach a pooled reader: {planted:?} then {analyzed:?}"
    );
}

/// The two-index lookup the statistics tests of `db.rs` plan, spelled again here since that module's tests are
/// private to it. Under the planted rows the key index looks selective and the planner takes it, and under the seeded
/// skew (one key holding nearly every row, five rows per session) it takes the session index. The planted rows make
/// the first plan independent of how the planner breaks a tie between two indexes that look alike without
/// statistics.
const CONTROL_SQL: &str =
    "SELECT id FROM requests WHERE key_id = ?1 AND session_id = ?2 ORDER BY received_at LIMIT 1";

/// The plan through a pooled reader, which plans on the statistics it loaded at its open. A test's reader opened on the
/// analyzed copy, and `analyzed` bumps the generation before each control, so `lend` reopens the reader first.
pub(crate) fn plan(db: &LedgerDb, sql: &str, params: impl rusqlite::Params) -> Vec<String> {
    db.read_blocking(|c| {
        let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
        let steps = stmt
            .query_map(params, |r| r.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(steps)
    })
    .unwrap()
}

/// Whether a step searches through `index` binding every one of `terms` as the plan prints them. A covering seek
/// prints `USING COVERING INDEX`, so the index is matched as the word after `INDEX` wherever it sits.
pub(crate) fn seeks(plan: &[String], index: &str, terms: &[&str]) -> bool {
    plan.iter().any(|step| {
        let words: Vec<&str> = step.split_whitespace().collect();
        step.starts_with("SEARCH ")
            && words.windows(2).any(|pair| pair == ["INDEX", index])
            && terms.iter().all(|term| step.contains(term))
    })
}

/// Whether a step walks a whole table under any of `names`, the tables and the aliases the statement spells.
pub(crate) fn walks(plan: &[String], names: &[&str]) -> bool {
    plan.iter().any(|step| {
        names.iter().any(|name| {
            *step == format!("SCAN {name}") || step.starts_with(&format!("SCAN {name} "))
        })
    })
}
