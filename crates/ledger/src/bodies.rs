//! Captured bodies, kept only for keys whose effective capture window is above zero, and the hourly purge
//! that enforces every retention window the ledger has, in slices on its own connection.

use std::sync::{Arc, LazyLock};

use phoebis_routing::DAY_MS;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Transaction};

use crate::db::begin_write;
use crate::pricing::PriceRevisions;
use crate::query::{bind_all, hour_ceil, period_bounds, BudgetedMember};
use crate::session_totals::SUMS_KEY_COLUMNS;
use crate::task::LedgerConfig;
use crate::{LedgerDb, LedgerError};

/// A stream longer than this is truncated in the capture; the ledger row still says the body was captured,
/// and the truncation is the price of a bounded in-flight table.
pub const MAX_CAPTURED_BODY: usize = 8 << 20;

/// Rows one purge transaction deletes at most, per family, a bodies slice bounded in bytes beside them: a slice holds
/// the writer lock for a fraction of the busy timeout, so the writer's batch waits behind one slice at most and never
/// behind a whole pass, and the WAL grows by a slice's pages.
pub const PURGE_SLICE: usize = 1_000;

/// About the bytes one bodies slice frees, the stored response counted at its length: the bytes a slice frees hold the
/// writer's lock, and 32 MiB holds it well under `BUSY_TIMEOUT` at the slowest disk read, where an hourly pass of 1
/// to 3 MB bodies held it 11 to 52 s. A body above the budget goes alone in a slice of its own, since a slice always
/// takes its first body: up to `proxy.max_request_bytes` and the 8 MiB response cap, 40 MiB at the defaults, still
/// well under the busy timeout. A waiting write stops the slice after the body in progress, so the budget caps a
/// slice in an idle hour.
pub const PURGE_SLICE_BYTES: usize = 32 << 20;

const DAY_S: i64 = 86_400;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Purged {
    pub attempts: usize,
    pub bodies: usize,
    /// The rows of `cooldown_spans` and `cooldown_segments` the pass deleted.
    pub cooldown_rows: usize,
    pub decisions: usize,
    pub events: usize,
    pub extra_usage_samples: usize,
    /// Apart from `requests`, since a feature call is no request row.
    pub feature_calls: usize,
    /// Apart from `requests`, since a mark is no request row.
    pub kept_warm_marks: usize,
    pub quota_samples: usize,
    pub requests: usize,
    pub rollups: usize,
    /// The rows of `session_sums` and `session_facts` the pass deleted.
    pub session_totals: usize,
}

/// The families the purge walks, in the order a pass cuts them.
#[derive(Clone, Copy)]
enum Family {
    Bodies,
    Requests,
    /// The per-session totals, at the requests' cutoff, so a session's sums count the requests that stand. The
    /// requests' family ends its slices before this one starts, so between the two, and after a stop that lands
    /// between them until the next pass, a sums row counts requests the purge took, which the next pass closes.
    SessionTotals,
    KeptWarmMarks,
    FeatureCalls,
    Events,
    Decisions,
    QuotaSamples,
    ExtraUsageSamples,
    Rollups,
    AccountRollups,
    /// With `CooldownSegments`, the cooldown rows that a lost clear, a crash or a deleted account left, at the rollups'
    /// cutoff. A clear deletes its own rows.
    CooldownSpans,
    CooldownSegments,
}

impl Family {
    const ALL: [Family; 13] = [
        Family::Bodies,
        Family::Requests,
        Family::SessionTotals,
        Family::KeptWarmMarks,
        Family::FeatureCalls,
        Family::Events,
        Family::Decisions,
        Family::QuotaSamples,
        Family::ExtraUsageSamples,
        Family::Rollups,
        Family::AccountRollups,
        Family::CooldownSpans,
        Family::CooldownSegments,
    ];

    /// The cutoff the family's slices cut at, `None` for a family kept forever. A body leaves at its own expiry.
    fn cutoff(self, cutoffs: &Cutoffs, now: i64) -> Option<i64> {
        match self {
            Family::Bodies => Some(now),
            Family::Requests
            | Family::SessionTotals
            | Family::KeptWarmMarks
            | Family::FeatureCalls
            | Family::Events
            | Family::Decisions => cutoffs.request,
            Family::QuotaSamples | Family::ExtraUsageSamples => cutoffs.sample,
            Family::Rollups
            | Family::AccountRollups
            | Family::CooldownSpans
            | Family::CooldownSegments => cutoffs.rollup,
        }
    }
}

/// Every family's cutoff, computed once per pass. Zero is "keep forever": the cutoff is `None` and the purge of
/// that family is skipped rather than run against a cutoff at the epoch.
#[derive(Clone, Copy)]
struct Cutoffs {
    request: Option<i64>,
    rollup: Option<i64>,
    sample: Option<i64>,
}

/// The requests' cutoff, `None` at a zero `retention_days`. The registry's history purge and the band refold read the
/// same one.
pub(crate) fn request_cutoff(retention_days: u32, now: i64) -> Option<i64> {
    (retention_days != 0).then(|| now - retention_days as i64 * DAY_MS)
}

/// The rollups' cutoff under a nonzero retention of `days` at `now`, in seconds as their hours are. The band refold
/// reads the same one through `first_kept_hour`.
fn rollup_cutoff(now: i64, days: u32) -> i64 {
    now / 1_000 - i64::from(days) * DAY_S
}

/// The first hour the rollup purge keeps under a retention of `days` at `now`, in milliseconds. The purge cuts in
/// seconds and drops every hour that starts before its cutoff.
pub(crate) fn first_kept_hour(now: i64, days: u32) -> i64 {
    hour_ceil(rollup_cutoff(now, days) * 1_000) * 1_000
}

impl Cutoffs {
    fn of(config: &LedgerConfig, now: i64) -> Cutoffs {
        let request = request_cutoff(config.retention_days, now);
        let rollup = (config.rollup_retention_days != 0)
            .then(|| rollup_cutoff(now, config.rollup_retention_days));
        // The samples' buckets are seconds while the requests' timestamps are milliseconds; one window, two units.
        let sample = request.map(|at| at / 1_000);
        Cutoffs {
            request,
            rollup,
            sample,
        }
    }
}

/// `run_retention_blocking` on a blocking worker. The writer still waits for one slice at most, since each slice is
/// its own transaction under the purger's lock. `budgeted` is every budgeted period of every pool member with a spend
/// budget, as `member_spends` takes them.
pub async fn run_retention(
    db: Arc<LedgerDb>,
    config: LedgerConfig,
    now: i64,
    budgeted: Vec<BudgetedMember>,
    prices: Arc<PriceRevisions>,
) -> Result<Purged, LedgerError> {
    crate::task::blocking(&db, move |db| {
        run_retention_blocking(db, &config, now, &budgeted, &prices)
    })
    .await
}

/// The pass on the calling thread: every family in slices, a family repeated while its slice says more rows wait, and
/// the sum. `prices` is the list the landings banded their requests under. The pass reads the ledger's retention stop
/// ahead of each family and each slice and answers what it cut so far where the stop is set. The session totals' family
/// still settles where the stop ended its slices, so no session whose rows a slice cut stays unsettled.
pub fn run_retention_blocking(
    db: &LedgerDb,
    config: &LedgerConfig,
    now: i64,
    budgeted: &[BudgetedMember],
    prices: &PriceRevisions,
) -> Result<Purged, LedgerError> {
    let cutoffs = Cutoffs::of(config, now);
    let mut purged = Purged::default();
    for family in Family::ALL {
        if db.retention_stopped() {
            break;
        }
        let Some(cutoff) = family.cutoff(&cutoffs, now) else {
            continue;
        };
        // Read ahead of the cut, which deletes the rows that name the sessions it touches.
        let touched = match family {
            Family::SessionTotals => Some(crate::session_totals::touched(db, cutoff)?),
            _ => None,
        };
        while !db.retention_stopped()
            && purge_slice(db, family, cutoff, budgeted, now, &mut purged)?
        {}
        if let Some(touched) = touched {
            purged.session_totals += crate::session_totals::settle(db, cutoff, prices, &touched)?;
        }
    }
    Ok(purged)
}

/// The bodies the slice takes next with their rowids, their request rows' request counts and the stored responses'
/// lengths, ordered by the cutoff column the expiry index covers with `rowid` breaking ties: `ORDER BY rowid` alone
/// plans as a scan of the table whatever index the filter has, and the slice would walk every row for its oldest
/// thousand. The join reads the bodies record's first column and the request row by its key, and SQLite answers
/// `length()` of a blob from the record's header, so no blob is read: the record's own `request_len_seen` sits behind
/// both blobs, and reading it would walk each row's overflow pages under the lock the budget exists to shorten. The
/// request row's `response_bytes` counts what the caller received, while the bodies row keeps what the bus delivered
/// up to the capture's bound, so a stored response counts at its own length.
const EXPIRED_BODY_BYTES: &str = "SELECT b.rowid, r.id IS NOT NULL, r.request_bytes, length(b.response_body) FROM bodies b LEFT JOIN requests r ON r.id = b.request_id WHERE b.expires_at <= ?1 ORDER BY b.expires_at, b.rowid LIMIT ?2";

/// What one body frees: the request as its row counts it, received whole since the capture never cuts it, at
/// `MAX_CAPTURED_BODY` where the count is null, and the stored response at its length, 0 where none was stored. A body
/// whose request row is gone counts the whole budget, since no smaller figure bounds a request blob that was never
/// cut.
fn body_bytes(request_row: bool, request: Option<i64>, response: Option<i64>) -> usize {
    if !request_row {
        return PURGE_SLICE_BYTES;
    }
    let request = request
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or(MAX_CAPTURED_BODY);
    let response = response
        .and_then(|bytes| usize::try_from(bytes).ok())
        .unwrap_or(0);
    request.saturating_add(response)
}

/// Deletes the expired bodies the byte budget admits, oldest first, one statement per body, and stops after the body
/// in progress once `waiting` answers true. The budget admits the longest prefix within `PURGE_SLICE_BYTES`, at least
/// one body. Answers the bodies deleted and whether this read left expired bodies behind, a body read past the budget
/// or an admitted one the yield left. A read of a full `PURGE_SLICE` sees no body past it, so the caller's count
/// answers that case.
fn delete_bodies(
    tx: &Transaction<'_>,
    now: i64,
    waiting: &dyn Fn() -> bool,
) -> Result<(usize, bool), LedgerError> {
    // The read ends before the first delete: a row deleted under a running select leaves undefined what it reads next.
    let (mut admitted, mut left_outside) = (Vec::new(), false);
    {
        let mut stmt = tx.prepare(EXPIRED_BODY_BYTES)?;
        let mut rows = stmt.query(params![now, PURGE_SLICE as i64])?;
        let mut bytes = 0usize;
        while let Some(row) = rows.next()? {
            bytes = bytes.saturating_add(body_bytes(row.get(1)?, row.get(2)?, row.get(3)?));
            if !admitted.is_empty() && bytes > PURGE_SLICE_BYTES {
                left_outside = true;
                break;
            }
            admitted.push(row.get::<_, i64>(0)?);
        }
    }
    let mut delete = tx.prepare("DELETE FROM bodies WHERE rowid = ?1")?;
    for (deleted, rowid) in admitted.iter().enumerate() {
        if deleted > 0 && waiting() {
            return Ok((deleted, true));
        }
        delete.execute([rowid])?;
    }
    Ok((admitted.len(), left_outside))
}

/// The attempts of the requests `PURGE_REQUESTS` selects next in the same transaction, so a request row never
/// outlives its attempts or the other way round. Ordered as the bodies slice is, by the received index.
const PURGE_ATTEMPTS: &str = "DELETE FROM attempts WHERE request_id IN (SELECT id FROM requests WHERE received_at < ?1 ORDER BY received_at, rowid LIMIT ?2)";

/// The guardrail matches of the requests `PURGE_REQUESTS` selects next in the same transaction, so no match outlives
/// its request. The same slice as the attempts'. The primary key is named: once statistics count few matches, SQLite
/// prices a walk of every match below a lookup per request, and a table grown past its statistics would then be walked
/// whole on every slice.
const PURGE_REQUEST_GUARDRAILS: &str = "DELETE FROM request_guardrails INDEXED BY sqlite_autoindex_request_guardrails_1 WHERE request_id IN (SELECT id FROM requests WHERE received_at < ?1 ORDER BY received_at, rowid LIMIT ?2)";

/// The advisor turns of the attempts that `PURGE_ATTEMPTS` takes, in the same slice, so no turn outlives its attempt.
/// The primary key is named for the reason `PURGE_REQUEST_GUARDRAILS` names it.
const PURGE_ATTEMPT_ITERATIONS: &str = "DELETE FROM attempt_iterations INDEXED BY sqlite_autoindex_attempt_iterations_1 WHERE request_id IN (SELECT id FROM requests WHERE received_at < ?1 ORDER BY received_at, rowid LIMIT ?2)";

const PURGE_REQUESTS: &str = "DELETE FROM requests WHERE rowid IN (SELECT rowid FROM requests WHERE received_at < ?1 ORDER BY received_at, rowid LIMIT ?2)";

/// The sums rows of each receipt hour before `?1`, the hour the requests' cutoff falls in, so every hour the slices
/// take ends at or before the cutoff. The table holds no rowid, so the slice selects its rows by their primary key
/// through the receipt-hour index, which holds the key.
pub(crate) static PURGE_SESSION_SUMS: LazyLock<String> = LazyLock::new(|| {
    let key = SUMS_KEY_COLUMNS.join(", ");
    format!("DELETE FROM session_sums WHERE ({key}) IN (SELECT {key} FROM session_sums WHERE received_hour < ?1 LIMIT ?2)")
});

/// Under the requests' cutoff and after their family, so a decision leaves in the pass that takes its request, which
/// was received before it was decided. One whose request never landed leaves at the same age by its own stamp.
const PURGE_DECISIONS: &str = "DELETE FROM decisions WHERE rowid IN (SELECT rowid FROM decisions WHERE at < ?1 ORDER BY at, rowid LIMIT ?2)";

const PURGE_KEPT_WARM_MARKS: &str = "DELETE FROM kept_warm_marks WHERE rowid IN (SELECT rowid FROM kept_warm_marks WHERE marked_at < ?1 LIMIT ?2)";

const PURGE_QUOTA_SAMPLES: &str = "DELETE FROM quota_samples WHERE rowid IN (SELECT rowid FROM quota_samples WHERE bucket < ?1 LIMIT ?2)";

const PURGE_EXTRA_USAGE_SAMPLES: &str = "DELETE FROM extra_usage_samples WHERE rowid IN (SELECT rowid FROM extra_usage_samples WHERE bucket < ?1 LIMIT ?2)";

const PURGE_COOLDOWN_SPANS: &str = "DELETE FROM cooldown_spans WHERE rowid IN (SELECT rowid FROM cooldown_spans WHERE until < ?1 LIMIT ?2)";

const PURGE_COOLDOWN_SEGMENTS: &str = "DELETE FROM cooldown_segments WHERE rowid IN (SELECT rowid FROM cooldown_segments WHERE hour < ?1 LIMIT ?2)";

/// One transaction under the purger over at most `PURGE_SLICE` rows of one family, selected by rowid, or by primary key
/// for the session totals, whose table holds no rowid, a bodies slice freeing about `PURGE_SLICE_BYTES` with the stored
/// response counted at its length, a body above it alone in its slice, so the writer waits behind one slice at most and
/// the slice holds the lock for a fraction of the busy timeout.
/// A bodies slice ends after the body in progress once a write is waiting, so that write waits for one body at most.
/// Adds what it deleted to `purged` and answers whether the family has more rows to purge in this pass: a full slice,
/// or a bodies slice cut short, means another may follow.
fn purge_slice(
    db: &LedgerDb,
    family: Family,
    cutoff: i64,
    budgeted: &[BudgetedMember],
    now: i64,
    purged: &mut Purged,
) -> Result<bool, LedgerError> {
    db.purge_yielding(|conn, waiting| {
        let tx = begin_write(conn)?;
        let slice = PURGE_SLICE as i64;
        let cut = |sql: &str, bound: i64, counter: &mut usize| -> Result<usize, LedgerError> {
            let n = tx.execute(sql, params![bound, slice])?;
            *counter += n;
            Ok(n)
        };
        // A bodies slice that stopped at the byte budget or for a waiting write left expired bodies behind, so its
        // family repeats short of a full slice.
        let mut over_budget = false;
        // Each arm adds to its family's counters and yields the count of the statement its slice bounds.
        let selected = match family {
            Family::Bodies => {
                let (bodies, left) = delete_bodies(&tx, now, waiting)?;
                over_budget = left;
                purged.bodies += bodies;
                bodies
            }
            Family::Requests => {
                tx.execute(PURGE_REQUEST_GUARDRAILS, params![cutoff, slice])?;
                tx.execute(PURGE_ATTEMPT_ITERATIONS, params![cutoff, slice])?;
                let attempts = tx.execute(PURGE_ATTEMPTS, params![cutoff, slice])?;
                let requests = tx.execute(PURGE_REQUESTS, params![cutoff, slice])?;
                // The request rows the slice deleted can be the older requests of a session that resumed above the
                // fill's cursor.
                if requests > 0 {
                    crate::session_totals::drop_cursor_under_way(&tx)?;
                }
                purged.attempts += attempts;
                purged.requests += requests;
                requests
            }
            Family::SessionTotals => cut(
                &PURGE_SESSION_SUMS,
                crate::rollup::hour_of(cutoff),
                &mut purged.session_totals,
            )?,
            // The marks', the samples' and the cooldown rows' slices each seek the index that leads with their cutoff
            // column, so a slice reads its oldest matches and no row behind them. The rollup tables' primary keys lead
            // with the hour, so theirs come oldest first as well.
            Family::KeptWarmMarks => {
                cut(PURGE_KEPT_WARM_MARKS, cutoff, &mut purged.kept_warm_marks)?
            }
            Family::FeatureCalls => cut(
                "DELETE FROM feature_calls WHERE rowid IN (SELECT rowid FROM feature_calls WHERE received_at < ?1 ORDER BY received_at, id LIMIT ?2)",
                cutoff,
                &mut purged.feature_calls,
            )?,
            Family::Events => cut(
                "DELETE FROM events WHERE rowid IN (SELECT rowid FROM events WHERE at < ?1 ORDER BY at, rowid LIMIT ?2)",
                cutoff,
                &mut purged.events,
            )?,
            Family::Decisions => cut(PURGE_DECISIONS, cutoff, &mut purged.decisions)?,
            Family::QuotaSamples => cut(PURGE_QUOTA_SAMPLES, cutoff, &mut purged.quota_samples)?,
            Family::ExtraUsageSamples => cut(
                PURGE_EXTRA_USAGE_SAMPLES,
                cutoff,
                &mut purged.extra_usage_samples,
            )?,
            Family::Rollups => {
                let rollups = purge_hourly_rollups(&tx, cutoff, budgeted, now)?;
                purged.rollups += rollups;
                rollups
            }
            Family::AccountRollups => cut(
                "DELETE FROM account_rollups_hourly WHERE rowid IN (SELECT rowid FROM account_rollups_hourly WHERE hour < ?1 LIMIT ?2)",
                cutoff,
                &mut purged.rollups,
            )?,
            // A span's `until` holds milliseconds, while the rollups' cutoff holds seconds.
            Family::CooldownSpans => cut(
                PURGE_COOLDOWN_SPANS,
                cutoff * 1_000,
                &mut purged.cooldown_rows,
            )?,
            Family::CooldownSegments => {
                cut(PURGE_COOLDOWN_SEGMENTS, cutoff, &mut purged.cooldown_rows)?
            }
        };
        tx.commit()?;
        Ok(over_budget || selected >= PURGE_SLICE)
    })
}

/// A budget sums its member's hourly rows over the whole active period, so a retention shorter than the period
/// would reopen an exhausted member before the period ends: a budgeted member's rows from its period's start on
/// stay, and the first purge past the period's end takes them; a member with both budgets keeps its rows from the
/// earlier start. Deletes at most `PURGE_SLICE` rows, the clause inside the slice's selection so no slice takes a
/// kept row.
fn purge_hourly_rollups(
    tx: &Transaction<'_>,
    cutoff: i64,
    budgeted: &[BudgetedMember],
    now: i64,
) -> Result<usize, LedgerError> {
    if budgeted.is_empty() {
        return Ok(tx.execute(
            "DELETE FROM rollups_hourly WHERE rowid IN (SELECT rowid FROM rollups_hourly WHERE hour < ?1 LIMIT ?2)",
            params![cutoff, PURGE_SLICE as i64],
        )?);
    }
    let mut args = vec![Value::Integer(cutoff), Value::Integer(PURGE_SLICE as i64)];
    let values: Vec<String> = budgeted
        .iter()
        .map(|m| {
            format!(
                "({})",
                bind_all(
                    &[
                        Value::Text(m.pool_id.clone()),
                        Value::Text(m.account_id.clone()),
                        Value::Integer(period_bounds(m.period, now).0 / 1_000),
                    ],
                    &mut args,
                )
            )
        })
        .collect();
    let sql = format!(
        "WITH budgeted(pool_id, account_id, since) AS (VALUES {}) \
         DELETE FROM rollups_hourly WHERE rowid IN (SELECT rowid FROM rollups_hourly WHERE hour < ?1 \
         AND NOT EXISTS (SELECT 1 FROM budgeted b WHERE b.pool_id = rollups_hourly.pool_id \
         AND b.account_id = rollups_hourly.account_id AND rollups_hourly.hour >= b.since) LIMIT ?2)",
        values.join(", ")
    );
    Ok(tx.execute(&sql, params_from_iter(args))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::plan_drift::{seeded, seeks, walks, PURGE_BINDS};

    /// The plan lines SQLite reads for `sql` with both parameters bound.
    fn plan(db: &LedgerDb, sql: &str) -> Vec<String> {
        db.read_blocking(|c| {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let lines = stmt
                .query_map(params![0, 1_000], |r| r.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(lines)
        })
        .unwrap()
    }

    #[test]
    fn each_slice_seeks_its_cutoff_index_and_neither_walks_nor_sorts_a_table() {
        let dir = tempfile::tempdir().unwrap();
        let db = LedgerDb::open(&dir.path().join("ledger.sqlite")).unwrap();
        for (sql, index) in [
            (EXPIRED_BODY_BYTES, "INDEX bodies_expires"),
            (PURGE_ATTEMPTS, "INDEX requests_received"),
            (PURGE_ATTEMPT_ITERATIONS, "INDEX requests_received"),
            (PURGE_REQUESTS, "INDEX requests_received"),
            (&*PURGE_SESSION_SUMS, "INDEX session_sums_received_hour"),
            (PURGE_DECISIONS, "INDEX decisions_at"),
            (PURGE_KEPT_WARM_MARKS, "INDEX kept_warm_marks_marked_at"),
            (PURGE_QUOTA_SAMPLES, "INDEX quota_samples_bucket"),
            (
                PURGE_EXTRA_USAGE_SAMPLES,
                "INDEX extra_usage_samples_bucket",
            ),
            (PURGE_COOLDOWN_SPANS, "INDEX cooldown_spans_until"),
            (PURGE_COOLDOWN_SEGMENTS, "INDEX cooldown_segments_hour"),
        ] {
            let lines = plan(&db, sql);
            assert!(
                lines.iter().any(|l| l.contains(index)),
                "{sql} seeks {index}: {lines:?}"
            );
            assert!(
                !lines
                    .iter()
                    .any(|l| l.contains("SCAN") || l.contains("TEMP B-TREE")),
                "{sql}: {lines:?}"
            );
        }
        let lines = plan(&db, EXPIRED_BODY_BYTES);
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with("SEARCH r USING INDEX sqlite_autoindex_requests_1")),
            "the byte read finds each request row by its key: {lines:?}"
        );
    }

    const NOW: i64 = 1_000;

    fn ledger() -> (tempfile::TempDir, LedgerDb) {
        let dir = tempfile::tempdir().unwrap();
        let db = LedgerDb::open(&dir.path().join("ledger.sqlite")).unwrap();
        (dir, db)
    }

    /// What every seeded request row carries as `response_bytes`: a compressed count, which the bound never reads.
    const COMPRESSED: i64 = 1_024;

    /// One seeded body: its request id, its request row's `request_bytes` (`None` for no row, `Some(None)` for a null
    /// count) and the length of its stored response blob (`None` for none stored).
    type Seeded<'a> = (&'a str, Option<Option<usize>>, Option<usize>);

    /// Bodies expired before `NOW` whatever their number, oldest first, each written as its `Seeded` names it. The
    /// request blob holds two bytes whatever its row counts, since the bound reads the row's count for it.
    fn expired(db: &LedgerDb, bodies: &[Seeded<'_>]) {
        db.write(|c| {
            let tx = c.transaction()?;
            for (at, (id, request, response)) in bodies.iter().enumerate() {
                if let Some(request) = request {
                    tx.execute(
                        "INSERT INTO requests (id, received_at, model, canonical_model, stream, kind, origin, \
                         outcome, attempts, request_bytes, response_bytes, bodies_captured) \
                         VALUES (?1, 0, 'm', 'm', 0, 'inference', 'client', 'succeeded', 1, ?2, ?3, 1)",
                        params![id, request.map(|bytes| bytes as i64), COMPRESSED],
                    )?;
                }
                tx.execute(
                    "INSERT INTO bodies (request_id, request_body, response_body, expires_at) \
                     VALUES (?1, x'7b7d', CASE WHEN ?2 IS NULL THEN NULL ELSE zeroblob(?2) END, ?3)",
                    params![
                        id,
                        response.map(|bytes| bytes as i64),
                        NOW - (bodies.len() - at) as i64
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
        .unwrap();
    }

    fn stored(db: &LedgerDb) -> Vec<String> {
        db.read_blocking(|c| {
            let mut stmt = c.prepare("SELECT request_id FROM bodies ORDER BY expires_at, rowid")?;
            let ids = stmt
                .query_map([], |r| r.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?;
            Ok(ids)
        })
        .unwrap()
    }

    /// One bodies slice at `NOW`: the bodies it took, oldest first, and whether it says more wait.
    fn take(db: &LedgerDb) -> (Vec<String>, bool) {
        let before = stored(db);
        let mut purged = Purged::default();
        let more = purge_slice(db, Family::Bodies, NOW, &[], NOW, &mut purged).unwrap();
        let after = stored(db);
        let taken: Vec<String> = before
            .into_iter()
            .filter(|id| !after.contains(id))
            .collect();
        assert_eq!(
            purged.bodies,
            taken.len(),
            "the count is the bodies it took"
        );
        (taken, more)
    }

    fn owned(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    #[test]
    fn a_bodies_slice_takes_the_longest_prefix_within_the_byte_budget_and_the_next_slice_the_rest()
    {
        let (_dir, db) = ledger();
        let quarter = PURGE_SLICE_BYTES / 4;
        // The first three fill the budget to the byte, so the fourth waits however small it is.
        expired(
            &db,
            &[
                ("half", Some(Some(2 * quarter)), None),
                ("quarter-1", Some(Some(quarter)), None),
                ("quarter-2", Some(Some(quarter)), None),
                ("byte-1", Some(Some(1)), None),
                ("byte-2", Some(Some(1)), None),
            ],
        );
        assert_eq!(
            take(&db),
            (owned(&["half", "quarter-1", "quarter-2"]), true),
            "the prefix within the budget, with rows left outside it"
        );
        assert_eq!(
            take(&db),
            (owned(&["byte-1", "byte-2"]), false),
            "the rest, and none left"
        );
    }

    #[test]
    fn a_bodies_slice_takes_purge_slice_rows_and_no_more_however_few_their_bytes() {
        let (_dir, db) = ledger();
        let ids: Vec<String> = (0..PURGE_SLICE + 5).map(|i| format!("b{i:04}")).collect();
        let bodies: Vec<_> = ids
            .iter()
            .map(|id| (id.as_str(), Some(Some(3)), Some(3)))
            .collect();
        expired(&db, &bodies);
        assert_eq!(take(&db), (ids[..PURGE_SLICE].to_vec(), true));
        assert_eq!(stored(&db), ids[PURGE_SLICE..]);
    }

    #[test]
    fn a_body_above_the_byte_budget_leaves_alone_in_a_slice_of_its_own() {
        let (_dir, db) = ledger();
        expired(
            &db,
            &[
                ("small-1", Some(Some(1)), None),
                ("large", Some(Some(PURGE_SLICE_BYTES + 1)), None),
                ("small-2", Some(Some(1)), None),
                ("small-3", Some(Some(1)), None),
            ],
        );
        assert_eq!(take(&db), (owned(&["small-1"]), true));
        assert_eq!(take(&db), (owned(&["large"]), true));
        assert_eq!(take(&db), (owned(&["small-2", "small-3"]), false));
    }

    #[test]
    fn a_body_whose_request_row_is_gone_leaves_alone_in_a_slice_of_its_own_and_is_still_taken() {
        let (_dir, db) = ledger();
        expired(
            &db,
            &[
                ("small-1", Some(Some(1)), None),
                ("orphan", None, None),
                ("small-2", Some(Some(1)), None),
            ],
        );
        assert_eq!(take(&db), (owned(&["small-1"]), true));
        assert_eq!(take(&db), (owned(&["orphan"]), true));
        assert_eq!(take(&db), (owned(&["small-2"]), false));
    }

    #[test]
    fn a_response_counts_at_its_stored_length_whatever_its_request_row_says_the_caller_received() {
        let (_dir, db) = ledger();
        // Each body frees 1 KiB of request and a response stored at the cap, which its request row counts at the
        // compressed 1 KiB: three take 24 MiB and 3 KiB of the budget, and a fourth would pass it.
        let ids = ["full-1", "full-2", "full-3", "full-4", "full-5"];
        let bodies: Vec<_> = ids
            .iter()
            .map(|id| (*id, Some(Some(1_024)), Some(MAX_CAPTURED_BODY)))
            .collect();
        expired(&db, &bodies);
        assert_eq!(take(&db), (owned(&ids[..3]), true));
        assert_eq!(take(&db), (owned(&ids[3..]), false));
    }

    #[test]
    fn a_null_request_count_counts_the_capture_cap_and_a_response_never_stored_counts_nothing() {
        // The null count fills the budget to the byte with the fill, so the tail waits for the next slice.
        let (_dir, db) = ledger();
        expired(
            &db,
            &[
                ("null-request", Some(None), None),
                (
                    "fill",
                    Some(Some(PURGE_SLICE_BYTES - MAX_CAPTURED_BODY)),
                    None,
                ),
                ("tail", Some(Some(1)), None),
            ],
        );
        assert_eq!(take(&db), (owned(&["null-request", "fill"]), true));
        assert_eq!(take(&db), (owned(&["tail"]), false));
        // Two requests that fill the budget to the byte go in one slice, since neither stored a response.
        let (_dir, db) = ledger();
        expired(
            &db,
            &[
                ("no-response", Some(Some(PURGE_SLICE_BYTES - 1)), None),
                ("byte", Some(Some(1)), None),
            ],
        );
        assert_eq!(take(&db), (owned(&["no-response", "byte"]), false));
    }

    #[test]
    fn a_write_begun_after_the_handoff_ends_a_bodies_slice_after_the_body_in_progress() {
        let (_dir, db) = ledger();
        let ids = ["b1", "b2", "b3", "b4", "b5"];
        let bodies: Vec<_> = ids.iter().map(|id| (*id, Some(Some(1)), None)).collect();
        expired(&db, &bodies);
        // On a file ledger the write takes the writer's mutex, apart from the purger's the slice holds. The slice reads
        // inside the write's closure, so the write has begun and not ended while it reads, as a batch blocked on the
        // slice's lock has.
        let slice = |write: bool| {
            db.purge_yielding(|conn, waiting| {
                let tx = begin_write(conn)?;
                let deleted = if write {
                    db.write(|_| delete_bodies(&tx, NOW, waiting))?
                } else {
                    delete_bodies(&tx, NOW, waiting)?
                };
                tx.commit()?;
                Ok(deleted)
            })
            .unwrap()
        };
        assert_eq!(
            slice(true),
            (1, true),
            "the write waits for one body, and the other four wait for the next slice"
        );
        assert_eq!(
            slice(false),
            (4, false),
            "with no write begun, the next slice takes the rest"
        );
    }

    #[test]
    fn the_bodies_purge_slice_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let steps = crate::db::plan_drift::plan(&db, EXPIRED_BODY_BYTES, PURGE_BINDS);
        assert!(
            seeks(&steps, "bodies_expires", &["expires_at<?"])
                && !walks(&steps, &["bodies", "b", "requests", "r"]),
            "{steps:?}"
        );
    }

    #[test]
    fn the_request_family_purge_slices_keep_their_plans_under_statistics() {
        let (_dir, db) = seeded();
        for sql in [PURGE_ATTEMPTS, PURGE_REQUEST_GUARDRAILS, PURGE_REQUESTS] {
            let steps = crate::db::plan_drift::plan(&db, sql, PURGE_BINDS);
            assert!(
                seeks(&steps, "requests_received", &["received_at<?"])
                    && !walks(&steps, &["attempts", "request_guardrails", "requests"]),
                "{sql}: {steps:?}"
            );
        }
    }

    #[test]
    fn the_decisions_purge_slice_keeps_its_plan_under_statistics() {
        let (_dir, db) = seeded();
        let steps = crate::db::plan_drift::plan(&db, PURGE_DECISIONS, PURGE_BINDS);
        assert!(
            seeks(&steps, "decisions_at", &["at<?"]) && !walks(&steps, &["decisions"]),
            "{steps:?}"
        );
    }

    #[test]
    fn a_pass_that_cuts_kept_warm_marks_alone_reports_them_apart_from_the_requests() {
        let (_dir, db) = ledger();
        // The requests' cutoff at `NOW` is 1_000 - 86_400_000 = -86_399_000, and the mark stands 1 ms below it.
        db.write(|c| {
            c.execute(
                "INSERT INTO kept_warm_marks (request_id, marked_at) VALUES ('r1', -86399001)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let purged = run_retention_blocking(
            &db,
            &LedgerConfig {
                retention_days: 1,
                ..LedgerConfig::default()
            },
            NOW,
            &[],
            &PriceRevisions::shipped(),
        )
        .unwrap();
        assert_eq!(
            purged,
            Purged {
                kept_warm_marks: 1,
                ..Purged::default()
            }
        );
    }

    #[test]
    fn a_span_and_a_segment_ahead_of_the_rollup_cutoff_are_cut_and_their_later_neighbors_stay() {
        let (_dir, db) = ledger();
        // The rollup cutoff at 176_400_000 ms is 176_400 - 86_400 = 90_000 s, the start of an hour. A span's `until`
        // holds milliseconds, so the earlier one ends at 90_000_000 - 1 and the later one at 90_000 * 1_000. A
        // segment's `hour` holds seconds, so the earlier one stands at 90_000 - 3_600 and the later one at 90_000. The
        // requests' retention stays at its default, so the rollup cutoff alone reaches these rows.
        let now = 176_400_000;
        db.write(|c| {
            c.execute(
                "INSERT INTO cooldown_spans (account_id, scope, hour, until) \
                 VALUES ('early', 'account', 0, 89999999), ('late', 'account', 0, 90000000)",
                [],
            )?;
            c.execute(
                "INSERT INTO cooldown_segments (account_id, scope, hour, seconds) \
                 VALUES ('early', 'account', 86400, 60), ('late', 'account', 90000, 60)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        let purged = run_retention_blocking(
            &db,
            &LedgerConfig {
                rollup_retention_days: 1,
                ..LedgerConfig::default()
            },
            now,
            &[],
            &PriceRevisions::shipped(),
        )
        .unwrap();
        assert_eq!(
            purged,
            Purged {
                cooldown_rows: 2,
                ..Purged::default()
            }
        );
        let left = db
            .read_blocking(|c| {
                let spans = c
                    .prepare("SELECT account_id, until FROM cooldown_spans")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<(String, i64)>>>()?;
                let segments = c
                    .prepare("SELECT account_id, hour FROM cooldown_segments")?
                    .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<Vec<(String, i64)>>>()?;
                Ok((spans, segments))
            })
            .unwrap();
        assert_eq!(
            left,
            (
                vec![("late".to_string(), 90_000_000)],
                vec![("late".to_string(), 90_000)]
            )
        );
    }
}
