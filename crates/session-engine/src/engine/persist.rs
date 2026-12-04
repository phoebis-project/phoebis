//! The engine's state across a restart: the session engine's sessions and agents, the warming's record of each agent
//! with its retained prompt, and the idle-age counters, written behind the map to the registry and read back once at
//! start. Each component builds and restores its own rows, and the engine above holds the dirty set, the one save of
//! both components' rows and the order of the load. The map stays the truth while the engine runs, and the store is
//! what the next process starts from. The relay's session memory has the same shape: a dirty set under revisions, one
//! flush at a time on the blocking pool, and an acknowledgment that retires only what the save carried. The facts
//! that a companion reports go to the registry the same way, each set as the report filed it, and the save that a
//! filing asks for runs at once.

use std::collections::BTreeMap;
#[cfg(any(test, feature = "debug-hooks"))]
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use phoebis_routing::RegistrySnapshot;
use phoebis_store::engine_state::BodyWrite;
use phoebis_store::{
    CompanionAgentRow, CompanionSessionRow, EngineBatch, EngineState, FactsKey, FactsKind,
    FactsRow, KeepaliveAgentRow, SessionRowKey,
};

use crate::engine::{Engine, Inner};
use crate::sessions::facts::{StoredSessionFacts, FACTS_RECORD_VERSION};
use crate::sessions::persist::{decode_session, session_row, SESSION_RECORD_VERSION};
use crate::sessions::state::{key_stands, Agent, SessionKey, MAIN_AGENT};
use crate::warming::agent::{warming_mut, AgentWarming};
use crate::warming::causes::{Reason, Wasted};
use crate::warming::config::KeepaliveTiming;
use crate::warming::observation::{Observation, RowAfterSave};
use crate::warming::persist::{decode_warming, Disposed, PersistedObservation};
use crate::warming::state::{Change, Changes};

/// One filed set: the value to write, or `None` where the row leaves, with the instant of the filing's report.
#[derive(Debug)]
pub(crate) struct FiledFacts {
    pub value: Option<Vec<u8>>,
    pub seen_at: i64,
    pub revision: u64,
}

/// The rows changed since their last acknowledged save, each under the revision of its latest change, and the rows
/// removed since, under the revision of the removal. Every key carries the key generation beside the store's
/// primary key, since `start` replaces a previous holder's session under a new generation in place and the batch
/// must name the old generation's row to delete it. A row sits in the changed half or the removed half, never both:
/// the later call wins.
#[derive(Debug, Default)]
pub(crate) struct Dirty {
    pub sessions: BTreeMap<SessionRowKey, u64>,
    pub agents: BTreeMap<(SessionRowKey, String), u64>,
    pub removed_sessions: BTreeMap<SessionRowKey, u64>,
    pub removed_agents: BTreeMap<(SessionRowKey, String), u64>,
    pub pools: BTreeMap<String, u64>,
    /// Each set of reported facts as its report filed it. The save writes the filed set and never reads one from the
    /// records, since a registration by another instance takes an agent's record out of the map while the set it
    /// reported still waits for its row.
    pub facts: BTreeMap<FactsKey, FiledFacts>,
    /// The leave of each stored set of one kind under a session, filed by a registration whose list leaves the kind
    /// out. Filing it takes back each set of the kind that is filed and not yet saved, and a set filed behind it
    /// stands, since the save runs the leaves of a kind ahead of its writes.
    pub fact_kinds: BTreeMap<(SessionRowKey, FactsKind), u64>,
}

/// What one flush carries, with the revision each row was read at, so the acknowledgment retires only those.
#[derive(Default)]
pub(crate) struct Snapshot {
    pub batch: EngineBatch,
    /// The rows held for a save, taken under the lock this snapshot was read under: a save that lands releases them,
    /// and one that fails puts them back in front of the ones held since.
    pub rows_after_save: Vec<RowAfterSave>,
    sessions: Vec<(SessionRowKey, u64)>,
    agents: Vec<((SessionRowKey, String), u64)>,
    /// The agent rows whose body this save seals (true) or clears (false), at the revision each was read at.
    bodies: Vec<((SessionRowKey, String), u64, bool)>,
    removed_sessions: Vec<(SessionRowKey, u64)>,
    removed_agents: Vec<((SessionRowKey, String), u64)>,
    pools: Vec<(String, u64)>,
    facts: Vec<(FactsKey, u64)>,
    fact_kinds: Vec<((SessionRowKey, FactsKind), u64)>,
}

/// An agent read back from its two rows: the session engine's record, the warming's, and the observation's fields
/// with its client label when the warming's row carried a recipe.
type Decoded = (Agent, AgentWarming, Option<PersistedObservation>);

/// An agent's two rows as the store answered them, either one absent.
#[derive(Default)]
struct AgentRows {
    agent: Option<CompanionAgentRow>,
    warming: Option<KeepaliveAgentRow>,
}

/// The agent its two rows describe, `None` unless both read under their record versions, so the load never restores a
/// record of one component without the other's.
fn decode_agent(
    agent_row: &CompanionAgentRow,
    warming_row: &KeepaliveAgentRow,
    timing: KeepaliveTiming,
) -> Option<Decoded> {
    let agent = crate::sessions::persist::decode_agent(agent_row)?;
    let (warming, observation) = decode_warming(warming_row, timing)?;
    Some((agent, warming, observation))
}

/// The bound of its key that a stored row with no slot passes at the load, which names the tally it counts in.
enum KeyBound {
    Agents,
    Sessions,
}

/// The stored rows with no slot that leave so that each key stands at its bounds of `max_sessions` entries and
/// `max_agents` agents with no slot, the row whose last report is oldest first and two of one instant in the order of
/// their session ids, each with the bound that it passes. An ended row is no input, since the load drops it as a
/// tombstone ahead of each bound.
fn past_key_bounds(
    sessions: &[CompanionSessionRow],
    by_session: &BTreeMap<SessionRowKey, BTreeMap<String, AgentRows>>,
    max_sessions: usize,
    max_agents: usize,
    now: i64,
) -> BTreeMap<SessionRowKey, KeyBound> {
    let mut by_key: BTreeMap<&str, Vec<(i64, SessionRowKey, usize)>> = BTreeMap::new();
    for row in sessions {
        let Some(payload) = decode_session(row).filter(|payload| !payload.ended) else {
            continue;
        };
        let session = payload.restore(now);
        if session.holds_slot() {
            continue;
        }
        let stored = row.session();
        // An agent with one of its two rows alone loads as no agent.
        let agents = by_session.get(&stored).map_or(0, |agents| {
            agents
                .values()
                .filter(|rows| rows.agent.is_some() && rows.warming.is_some())
                .count()
        });
        by_key
            .entry(&row.key_id)
            .or_default()
            .push((session.last_report_at, stored, agents));
    }
    let mut past = BTreeMap::new();
    for mut rows in by_key.into_values() {
        rows.sort_by(|a, b| (a.0, &a.1.session_id).cmp(&(b.0, &b.1.session_id)));
        let mut entries = rows.len();
        let mut agents: usize = rows.iter().map(|(_, _, agents)| agents).sum();
        for (_, stored, row_agents) in rows {
            let bound = if entries > max_sessions {
                KeyBound::Sessions
            } else if agents > max_agents {
                KeyBound::Agents
            } else {
                break;
            };
            past.insert(stored, bound);
            entries -= 1;
            agents -= row_agents;
        }
    }
    past
}

pub(crate) fn persist_key_of(key: &SessionKey, key_generation: i64) -> SessionRowKey {
    SessionRowKey {
        key_id: key.0.clone(),
        key_generation,
        session_id: key.1.clone(),
    }
}

fn session_key_of(row: &SessionRowKey) -> SessionKey {
    (row.key_id.clone(), row.session_id.clone())
}

impl Inner {
    fn bump(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }

    fn persist_key(&self, key: &SessionKey) -> Option<SessionRowKey> {
        self.sessions
            .entries
            .get(key)
            .map(|session| persist_key_of(key, session.key_generation))
    }

    /// The session's row is dirty under the generation it is held under now.
    pub(crate) fn touch_session(&mut self, key: &SessionKey) {
        let Some(row) = self.persist_key(key) else {
            return;
        };
        let revision = self.bump();
        self.dirty.removed_sessions.remove(&row);
        self.dirty.sessions.insert(row, revision);
    }

    /// The agent's rows are dirty under its session's generation now.
    pub(crate) fn touch_agent(&mut self, key: &SessionKey, agent_id: &str) {
        let Some(row) = self
            .sessions
            .entries
            .get(key)
            .filter(|session| session.agents.contains_key(agent_id))
            .map(|session| persist_key_of(key, session.key_generation))
        else {
            return;
        };
        let revision = self.bump();
        let row = (row, agent_id.to_string());
        self.dirty.removed_agents.remove(&row);
        self.dirty.agents.insert(row, revision);
    }

    pub(crate) fn touch_pool(&mut self, pool_id: &str) {
        let revision = self.bump();
        self.dirty.pools.insert(pool_id.to_string(), revision);
    }

    /// The agent's rows go at the next save, under the generation its session is held under: called while the agent
    /// is still in the map.
    pub(crate) fn forget_agent(&mut self, key: &SessionKey, agent_id: &str) {
        let Some(row) = self.persist_key(key) else {
            return;
        };
        self.file_removed_agent(row, agent_id.to_string());
    }

    /// The session's row and every agent row under it go at the next save, filed under the generation the rows were
    /// saved under: called before the session leaves the map or a start replaces it.
    pub(crate) fn forget_session(&mut self, key: &SessionKey) {
        let Some(row) = self.persist_key(key) else {
            return;
        };
        let agents: Vec<String> = self.sessions.entries[key].agents.keys().cloned().collect();
        for agent_id in agents {
            self.file_removed_agent(row.clone(), agent_id);
        }
        self.file_removed_session(row);
    }

    fn file_removed_session(&mut self, row: SessionRowKey) {
        let revision = self.bump();
        self.dirty.sessions.remove(&row);
        self.dirty.removed_sessions.insert(row, revision);
    }

    fn file_removed_agent(&mut self, row: SessionRowKey, agent_id: String) {
        let revision = self.bump();
        let row = (row, agent_id);
        self.dirty.agents.remove(&row);
        self.dirty.removed_agents.insert(row, revision);
    }

    /// Files one set of reported facts for the next save under the session's row key, `None` filing the row's leave.
    /// A later filing under the same key replaces the earlier one, so the save writes the last set applied under the
    /// lock.
    pub(crate) fn file_facts(
        &mut self,
        row: &SessionRowKey,
        kind: FactsKind,
        agent_id: &str,
        value: Option<Vec<u8>>,
        seen_at: i64,
    ) {
        let revision = self.bump();
        self.dirty.facts.insert(
            FactsKey {
                session: row.clone(),
                kind,
                agent_id: agent_id.to_string(),
            },
            FiledFacts {
                value,
                seen_at,
                revision,
            },
        );
    }

    /// Files the leave of each stored set of `kind` under the session, and takes back each set of that kind and
    /// session that is filed and not yet saved. A set filed behind it stands.
    pub(crate) fn file_kind_leave(&mut self, row: &SessionRowKey, kind: FactsKind) {
        let revision = self.bump();
        self.dirty
            .facts
            .retain(|key, _| !(key.session == *row && key.kind == kind));
        self.dirty.fact_kinds.insert((row.clone(), kind), revision);
    }

    /// Drops each filed set whose key the registry no longer holds under the generation that filed it. The key's
    /// delete took the stored rows and the save writes no set of such a generation, so the entry would wait for the
    /// next landed save for nothing.
    pub(crate) fn forget_facts_of_dead_keys(&mut self, snapshot: &RegistrySnapshot) {
        self.dirty
            .facts
            .retain(|key, _| key_stands(snapshot, &key.session.key_id, key.session.key_generation));
    }

    /// The batch the dirty sets name, read as the map stands now, each row with the revision it was read at, and the
    /// ledger rows held for a save. No dirty entry is cleared here: `acknowledge` does that once the save has landed.
    /// `close` takes the records out of the map and leaves their marks, and `flush_blocking` reads no snapshot behind
    /// it. A filed set of reported facts goes as its report filed it, whatever the map holds.
    pub(crate) fn persist_snapshot(&mut self, now: i64) -> Snapshot {
        let mut snapshot = Snapshot {
            rows_after_save: self.warming.take_rows_after_save(),
            ..Snapshot::default()
        };
        for (row, revision) in &self.dirty.sessions {
            if let Some(session) = self
                .sessions
                .held_by(&session_key_of(row), row.key_generation)
            {
                match session_row(row, session, now) {
                    Ok(session_row) => {
                        snapshot.batch.sessions.push(session_row);
                        snapshot
                            .batch
                            .session_reports
                            .push((row.clone(), session.last_report_at));
                    }
                    Err(error) => {
                        tracing::warn!(key = %row.key_id, session = %row.session_id, %error, "a session's row could not be written")
                    }
                }
            }
            snapshot.sessions.push((row.clone(), *revision));
        }
        for ((row, agent_id), revision) in &self.dirty.agents {
            let key = session_key_of(row);
            if let Some(agent) = self
                .sessions
                .held_by(&key, row.key_generation)
                .and_then(|session| session.agents.get(agent_id))
            {
                let warming = self.warming.held(&key, agent_id);
                // Both of the agent's rows or neither, so no batch writes one of them beside a stale other.
                match (
                    crate::sessions::persist::agent_row(row, agent, now),
                    crate::warming::persist::agent_row(row, agent, warming, now),
                ) {
                    (Ok(agent_row), Ok(warming_row)) => {
                        let sealed = match warming_row.body_write {
                            BodyWrite::Keep => None,
                            BodyWrite::Clear => Some(false),
                            BodyWrite::Seal(_) => Some(true),
                        };
                        if let Some(sealed) = sealed {
                            snapshot.bodies.push((
                                (row.clone(), agent_id.clone()),
                                *revision,
                                sealed,
                            ));
                        }
                        snapshot.batch.agents.push(agent_row);
                        snapshot.batch.warming_agents.push(warming_row);
                    }
                    (Err(error), _) | (_, Err(error)) => {
                        tracing::warn!(key = %row.key_id, session = %row.session_id, agent = %agent_id, %error, "an agent's row could not be written")
                    }
                }
            }
            snapshot
                .agents
                .push(((row.clone(), agent_id.clone()), *revision));
        }
        for (row, revision) in &self.dirty.removed_sessions {
            snapshot.batch.removed_sessions.push(row.clone());
            snapshot.removed_sessions.push((row.clone(), *revision));
        }
        for ((row, agent_id), revision) in &self.dirty.removed_agents {
            snapshot
                .batch
                .removed_agents
                .push((row.clone(), agent_id.clone()));
            snapshot
                .removed_agents
                .push(((row.clone(), agent_id.clone()), *revision));
        }
        for (key, filed) in &self.dirty.facts {
            match &filed.value {
                Some(value) => snapshot.batch.facts.push(FactsRow {
                    key: key.clone(),
                    record_version: FACTS_RECORD_VERSION,
                    value: value.clone(),
                    seen_at: filed.seen_at,
                }),
                None => snapshot.batch.removed_facts.push(key.clone()),
            }
            snapshot.facts.push((key.clone(), filed.revision));
        }
        for ((row, kind), revision) in &self.dirty.fact_kinds {
            snapshot.batch.removed_fact_kinds.push((row.clone(), *kind));
            snapshot.fact_kinds.push(((row.clone(), *kind), *revision));
        }
        for (pool_id, revision) in &self.dirty.pools {
            snapshot
                .batch
                .counters
                .extend(self.warming.counter_rows(pool_id));
            snapshot.pools.push((pool_id.clone(), *revision));
        }
        snapshot.batch.purge_counters_before = self.warming.purge_cutoff();
        snapshot
    }

    /// The rows a landed save carried go to the lists of their kinds, which the flush drains once the lock is released.
    pub(crate) fn release_rows(&mut self, rows: Vec<RowAfterSave>) {
        for row in rows {
            match row {
                RowAfterSave::Settlement(settlement) => self.warming.settlements.push(settlement),
                RowAfterSave::Skipped(skip) => self.warming.skipped.push(skip),
                RowAfterSave::Credit(credit) => self.warming.credits.push(credit),
            }
        }
    }

    /// Retires what a landed save carried: an entry leaves only while its revision is the one saved, so a change
    /// since the snapshot keeps it dirty for the next flush. The body the save sealed or cleared is the registry's
    /// whatever moved since, while the mark asking for a seal leaves only with its row's entry, since a recipe set
    /// after the snapshot is a body this save did not carry.
    pub(crate) fn acknowledge(&mut self, snapshot: &Snapshot) {
        for ((row, agent_id), revision, sealed) in &snapshot.bodies {
            let unchanged =
                self.dirty.agents.get(&(row.clone(), agent_id.clone())) == Some(revision);
            let key = session_key_of(row);
            if self
                .sessions
                .held_by(&key, row.key_generation)
                .is_some_and(|session| session.agents.contains_key(agent_id))
            {
                self.warming.settle_body(&key, agent_id, *sealed, unchanged);
            }
        }
        fn retire<K: Ord, V>(
            dirty: &mut BTreeMap<K, V>,
            saved: &[(K, u64)],
            revision: impl Fn(&V) -> u64,
        ) {
            for (key, saved_revision) in saved {
                if dirty
                    .get(key)
                    .is_some_and(|value| revision(value) == *saved_revision)
                {
                    dirty.remove(key);
                }
            }
        }
        retire(&mut self.dirty.sessions, &snapshot.sessions, |revision| {
            *revision
        });
        retire(&mut self.dirty.agents, &snapshot.agents, |revision| {
            *revision
        });
        retire(
            &mut self.dirty.removed_sessions,
            &snapshot.removed_sessions,
            |revision| *revision,
        );
        retire(
            &mut self.dirty.removed_agents,
            &snapshot.removed_agents,
            |revision| *revision,
        );
        retire(&mut self.dirty.pools, &snapshot.pools, |revision| *revision);
        retire(
            &mut self.dirty.fact_kinds,
            &snapshot.fact_kinds,
            |revision| *revision,
        );
        retire(&mut self.dirty.facts, &snapshot.facts, |filed| {
            filed.revision
        });
        self.warming
            .purge_landed(snapshot.batch.purge_counters_before);
    }

    /// `discard` for a recipe the load does not keep. The generation stays: nothing from before the restart can
    /// land, so no late result needs fencing off.
    fn discard_at_load(
        &mut self,
        key: &SessionKey,
        agent_id: &str,
        reason: Reason,
        wasted: Option<Wasted>,
    ) {
        let Changes(changes) = self
            .warming
            .discard(&self.sessions, key, agent_id, reason, wasted);
        self.apply_changes(Changes(
            changes
                .into_iter()
                .filter(|change| !matches!(change, Change::Ended { .. }))
                .collect(),
        ));
    }

    /// The rows the store answered, restored within the limits the file sets now rather than the ones the save ran
    /// under: the sessions that hold a slot newest first, each with its main agent and then its other agents newest
    /// first, each key's sessions with no slot newest last report first while the key's bounds allow, and the recipes
    /// of what was restored newest first while the retained bytes allow. What does not fit is disposed, its rows
    /// filed for deletion and each recipe among them counted as evicted. Agents without a session row, ended sessions,
    /// released records whose leave has passed, rows of an older version and rows this build cannot read go too, and so
    /// does each agent whose two rows do not both read, with both of its rows.
    fn restore_persisted(
        &mut self,
        EngineState {
            sessions,
            agents,
            warming_agents,
            counters,
        }: EngineState,
        now: i64,
    ) {
        let (max_agents, max_sessions, max_retained_bytes, timing) = (
            self.sessions.max_agents,
            self.sessions.max_sessions,
            self.warming.max_retained_bytes,
            self.warming.timing,
        );
        self.warming.restore_counters(counters);
        let mut by_session: BTreeMap<SessionRowKey, BTreeMap<String, AgentRows>> = BTreeMap::new();
        for row in agents {
            let rows = by_session
                .entry(row.session())
                .or_default()
                .entry(row.agent_id.clone())
                .or_default();
            rows.agent = Some(row);
        }
        for row in warming_agents {
            let rows = by_session
                .entry(row.session())
                .or_default()
                .entry(row.agent_id.clone())
                .or_default();
            rows.warming = Some(row);
        }
        let mut sessions = sessions;
        sessions.sort_by(|a, b| {
            b.updated_at.cmp(&a.updated_at).then_with(|| {
                (&a.key_id, a.key_generation, &a.session_id).cmp(&(
                    &b.key_id,
                    b.key_generation,
                    &b.session_id,
                ))
            })
        });
        let past_key = past_key_bounds(&sessions, &by_session, max_sessions, max_agents, now);
        let mut by_sessions = Disposed::default();
        let mut by_agents = Disposed::default();
        let mut by_bytes = 0usize;
        let mut dropped = 0usize;
        let mut unopened: Vec<(SessionKey, String)> = Vec::new();
        let mut held: Vec<(i64, SessionKey, String, Observation)> = Vec::new();
        // Raised at each insert, so it counts the agents of the session in the making before that session joins
        // the map.
        let mut agent_count = self.sessions.agent_count();
        let mut live_sessions = self.sessions.live_sessions();
        for row in sessions {
            let stored = row.session();
            let agent_rows = by_session.remove(&stored).unwrap_or_default();
            // Counted for one line after the loop rather than one per row: every row an upgrade finds is one of them.
            if row.record_version < SESSION_RECORD_VERSION {
                dropped += 1;
                for agent_id in agent_rows.into_keys() {
                    self.file_removed_agent(stored.clone(), agent_id);
                }
                self.file_removed_session(stored);
                continue;
            }
            let payload = decode_session(&row);
            let Some(payload) = payload else {
                tracing::warn!(key = %row.key_id, session = %row.session_id, "a saved session could not be read and is dropped");
                self.file_removed_session(stored);
                continue;
            };
            let key: SessionKey = (row.key_id.clone(), row.session_id.clone());
            // An ended session is a tombstone for reports still in flight, and none of those survive the restart. A
            // second row under the same ids is an older generation's, which a newer one replaced.
            if payload.ended || self.sessions.entries.contains_key(&key) {
                self.file_removed_session(stored);
                continue;
            }
            // Read before any limit, so a main agent this build cannot read counts as none. An agent with one of its
            // two rows alone reads as no agent, and both of its rows go.
            let mut agents: Vec<(CompanionAgentRow, KeepaliveAgentRow, Option<Decoded>)> =
                Vec::new();
            for (agent_id, rows) in agent_rows {
                let AgentRows {
                    agent: Some(agent_row),
                    warming: Some(warming_row),
                } = rows
                else {
                    tracing::warn!(key = %row.key_id, session = %row.session_id, agent = %agent_id, "a saved agent could not be read and is dropped");
                    self.file_removed_agent(stored.clone(), agent_id);
                    continue;
                };
                let decoded = decode_agent(&agent_row, &warming_row, timing);
                if decoded.is_none() {
                    tracing::warn!(key = %row.key_id, session = %row.session_id, agent = %agent_id, "a saved agent could not be read and is dropped");
                }
                agents.push((agent_row, warming_row, decoded));
            }
            // Every report the mod sends names the main agent, so a session restored without one could never be
            // re-adopted.
            if !agents.iter().any(|(agent_row, _, decoded)| {
                agent_row.agent_id == MAIN_AGENT && decoded.is_some()
            }) {
                tracing::warn!(key = %row.key_id, session = %row.session_id, "a saved session without a readable main agent is dropped");
                self.file_removed_session(stored);
                continue;
            }
            let mut session = payload.restore(now);
            let mut warming_agents = BTreeMap::new();
            // A session that has sent no real request the caps admit holds no slot of either cap and counts toward
            // neither, so its key's bounds alone decide whether it stays.
            let holds_slot = session.holds_slot();
            let over = if !holds_slot {
                match past_key.get(&stored) {
                    Some(KeyBound::Sessions) => Some(&mut by_sessions),
                    Some(KeyBound::Agents) => Some(&mut by_agents),
                    None => None,
                }
            } else if live_sessions >= max_sessions {
                Some(&mut by_sessions)
            } else if agent_count >= max_agents {
                Some(&mut by_agents)
            } else {
                None
            };
            if let Some(tally) = over {
                tally.sessions += 1;
                for (_, warming_row, decoded) in agents {
                    self.warming.dispose_loaded(
                        &key,
                        &warming_row,
                        decoded.map(|(_, warming, _)| warming),
                        tally,
                    );
                }
                self.file_removed_session(stored);
                continue;
            }
            agents.sort_by(|(a, _, _), (b, _, _)| {
                (b.agent_id == MAIN_AGENT)
                    .cmp(&(a.agent_id == MAIN_AGENT))
                    .then_with(|| b.updated_at.cmp(&a.updated_at))
                    .then_with(|| a.agent_id.cmp(&b.agent_id))
            });
            for (agent_row, mut warming_row, decoded) in agents {
                let Some((agent, mut warming, observation)) = decoded else {
                    self.file_removed_agent(stored.clone(), agent_row.agent_id);
                    continue;
                };
                // The sweep has not run yet at the load, and a leave that passed while the router was down is already
                // due, so the record goes here, before the cap read below can give it a live agent's slot.
                if agent.leave_passed(now) {
                    self.file_removed_agent(stored.clone(), agent_row.agent_id);
                    continue;
                }
                // Read off the row rather than the opened body, so a blob that no longer opens is cleared by the
                // agent's next save.
                warming.body_saved = warming_row.body_size > 0;
                if holds_slot && agent_count >= max_agents {
                    self.warming
                        .dispose_loaded(&key, &warming_row, Some(warming), &mut by_agents);
                    self.file_removed_agent(stored.clone(), agent_row.agent_id);
                    continue;
                }
                self.sessions.next_incarnation =
                    self.sessions.next_incarnation.max(agent.incarnation);
                let agent_id = agent_row.agent_id.clone();
                // The observation's restore reads the row's other columns alone, so the opened prompt moves out.
                match (observation, warming_row.body.take()) {
                    (None, _) => {}
                    (Some(observation), Some(body)) => {
                        match observation.restore(&warming_row, body) {
                            Some(observation) => held.push((
                                warming_row.updated_at,
                                key.clone(),
                                agent_id.clone(),
                                observation,
                            )),
                            None => unopened.push((key.clone(), agent_id.clone())),
                        }
                    }
                    // The prompt is sealed under the storage key and bound to its row. One that no longer opens is
                    // gone, and the agent keeps everything else.
                    (Some(_), None) => unopened.push((key.clone(), agent_id.clone())),
                }
                session.agents.insert(agent_id.clone(), agent);
                warming_agents.insert(agent_id, warming);
                if holds_slot {
                    agent_count += 1;
                }
            }
            if holds_slot {
                live_sessions += 1;
            }
            self.sessions.entries.insert(key.clone(), session);
            self.warming.agents.insert(key, warming_agents);
        }
        // Agent rows of either table whose session row is gone or was dropped above.
        for (stored, rows) in by_session {
            for agent_id in rows.into_keys() {
                self.file_removed_agent(stored.clone(), agent_id);
            }
        }
        for (key, agent_id) in unopened {
            tracing::info!(key = %key.0, session = %key.1, agent = %agent_id, "a saved keepalive prompt could not be opened and is dropped");
            self.discard_at_load(&key, &agent_id, Reason::Reset, None);
        }
        held.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| (&a.1, &a.2).cmp(&(&b.1, &b.2))));
        for (_, key, agent_id, observation) in held {
            let size = observation.recipe.size;
            self.warming.retained += size;
            let warming = warming_mut(&mut self.warming.agents, &key, &agent_id)
                .expect("the agent the load just restored");
            let expires = warming.expires;
            warming.current = Some(observation);
            if let Some(expires) = expires.filter(|expires| *expires <= now) {
                tracing::info!(
                    key = %key.0,
                    session = %key.1,
                    agent = %agent_id,
                    expires = %phoebis_store::utc_stamp(expires),
                    "a keepalive recipe's entry lapsed while the router was down"
                );
                self.discard_at_load(
                    &key,
                    &agent_id,
                    Reason::ExpiredAtRestart,
                    Some(Wasted::Expired),
                );
                continue;
            }
            if self.warming.retained > max_retained_bytes {
                by_bytes += 1;
                self.discard_at_load(&key, &agent_id, Reason::Evicted, Some(Wasted::Evicted));
            }
        }
        if dropped > 0 {
            tracing::warn!(
                dropped,
                "saved sessions of an older record version are dropped, since their probes carry no funding or no usage to settle under"
            );
        }
        if by_sessions.sessions > 0 {
            tracing::info!(
                sessions = by_sessions.sessions,
                agents = by_sessions.agents,
                recipes = by_sessions.recipes,
                max_sessions,
                "sessions past max_sessions were not restored"
            );
        }
        if by_agents.agents > 0 {
            tracing::info!(
                sessions = by_agents.sessions,
                agents = by_agents.agents,
                recipes = by_agents.recipes,
                max_agents,
                "agents past max_agents were not restored"
            );
        }
        if by_bytes > 0 {
            tracing::info!(
                recipes = by_bytes,
                max_retained_bytes,
                "keepalive recipes past max_retained_bytes were not restored"
            );
        }
    }
}

impl Engine {
    /// Reads back what the last process saved, at start and before the scheduler ticks, bounded by the current limits.
    /// The rows the load drops or rewrites are saved before it returns, so the store and the map agree from here.
    pub async fn load_persisted(self: &Arc<Self>) {
        if !self.lock().sessions.entries.is_empty() {
            tracing::warn!("the session engine's saved state is read once, at start, and this engine already holds sessions");
            return;
        }
        let store = self.parts.store.clone();
        let loaded = match tokio::task::spawn_blocking(move || store.load_engine_state()).await {
            Ok(Ok(loaded)) => loaded,
            Ok(Err(error)) => {
                tracing::warn!(%error, "the session engine's saved state could not be read, so the engine starts empty");
                return;
            }
            Err(error) => {
                tracing::warn!(%error, "the session engine's saved state could not be read, so the engine starts empty");
                return;
            }
        };
        let now = self.now();
        {
            let mut inner = self.lock();
            // A load over sessions already held would file the removal of rows the engine holds live.
            if !inner.sessions.entries.is_empty() {
                return;
            }
            inner.restore_persisted(loaded, now);
        }
        self.flush_persisted().await;
    }

    /// The stored facts of `sessions`, read from the registry on the blocking pool. A session with no stored set has no
    /// entry. A row that does not open, a value that does not parse and a row of another record version read as no
    /// fact, and so does each row where the read itself fails.
    pub async fn stored_facts(
        &self,
        sessions: Vec<SessionRowKey>,
    ) -> BTreeMap<SessionRowKey, StoredSessionFacts> {
        let store = self.parts.store.clone();
        let rows = match tokio::task::spawn_blocking(move || store.load_companion_facts(&sessions))
            .await
        {
            Ok(Ok(rows)) => rows,
            Ok(Err(error)) => {
                tracing::warn!(%error, "the stored facts could not be read, so each session reads none");
                return BTreeMap::new();
            }
            Err(error) => {
                tracing::warn!(%error, "the stored facts could not be read, so each session reads none");
                return BTreeMap::new();
            }
        };
        let decoded = crate::sessions::facts::decode(rows);
        for id in &decoded.unreadable {
            tracing::warn!(key = %id.key_id, session = %id.session_id, "a stored set of reported facts could not be read, so it reads as no fact");
        }
        decoded.stored
    }

    /// A snapshot, its save and its acknowledgment, on the blocking pool under the flush lock whole: two flushes never
    /// overlap, an older batch never follows a newer one to the store, and a flush whose caller went away still runs
    /// to its end, so the shutdown's flush queues behind it. A failed save keeps every row dirty for the next flush
    /// and holds back the ledger rows waiting on it. A landed save releases them, and they reach the ledger here.
    pub async fn flush_persisted(self: &Arc<Self>) {
        let engine = self.clone();
        if let Err(error) = tokio::task::spawn_blocking(move || engine.flush_blocking()).await {
            tracing::warn!(%error, "the session engine's flush did not finish");
        }
        self.flush();
    }

    /// Asks the save worker for a save. The worker runs one save at a time. A call that arrives while a save runs is
    /// kept as one stored wakeup, so the worker saves once more and no caller holds a thread while it waits. The worker
    /// starts with the first call, inside the runtime that serves the route, and ends when the engine's token fires.
    pub(crate) fn save_soon(self: &Arc<Self>) {
        self.save_worker.get_or_init(|| {
            let wanted = self.save_wanted.clone();
            let cancel = self.cancel.clone();
            let engine = Arc::downgrade(self);
            tokio::spawn(async move {
                loop {
                    // The token first, as in the periodic flusher: a wakeup that is stored when it fires starts no
                    // further save, so the shutdown's save stays the last one that starts.
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = wanted.notified() => {}
                    }
                    // The worker holds the engine for the length of one save alone, so it keeps no engine alive.
                    let Some(engine) = engine.upgrade() else {
                        return;
                    };
                    engine.flush_persisted().await;
                }
            });
        });
        self.save_wanted.notify_one();
    }

    fn flush_blocking(&self) {
        #[cfg(any(test, feature = "debug-hooks"))]
        self.hooks.raise(&self.hooks.persist_entries);
        // A panic inside a flush poisons the lock, which orders flushes and guards no invariant of its own.
        let _flushing = self
            .flush_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let now = self.now();
        let mut snapshot = {
            let mut inner = self.lock();
            // The maps are cleared, so a batch read here carries no agent's row, and neither an empty one nor a landed
            // save says that the registry dropped a probe. Nothing is written, retired or released, and the next start
            // settles each probe that the registry still holds.
            if inner.cleared {
                return;
            }
            inner.persist_snapshot(now)
        };
        #[cfg(any(test, feature = "debug-hooks"))]
        self.hooks.raise(&self.hooks.persist_snapshots);
        let rows = std::mem::take(&mut snapshot.rows_after_save);
        // Nothing to write means the registry already holds every row, which releases the held rows too.
        if snapshot.batch.is_empty() {
            let mut inner = self.lock();
            inner.acknowledge(&snapshot);
            inner.release_rows(rows);
            return;
        }
        match self.parts.store.save_engine_state(&snapshot.batch) {
            Ok(()) => {
                let mut inner = self.lock();
                inner.acknowledge(&snapshot);
                inner.release_rows(rows);
                if std::mem::take(&mut inner.persist_failing) {
                    tracing::info!("the session engine's state reaches the registry again");
                }
            }
            Err(error) => {
                let mut inner = self.lock();
                inner.warming.return_unsaved_rows(rows);
                if !inner.persist_failing {
                    inner.persist_failing = true;
                    tracing::warn!(%error, "the session engine's state could not be written to the registry, so the engine keeps it and retries at every flush");
                }
            }
        }
    }

    /// The periodic flusher. It ends when the engine's token fires and is joined rather than aborted, so a save it
    /// started is acknowledged before the task returns.
    pub fn spawn_persist_flush(self: Arc<Self>, every: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // The first tick completes at once, before anything could have changed.
            tick.tick().await;
            loop {
                // The token first, so a tick that is due when it fires starts no further flush.
                tokio::select! {
                    biased;
                    _ = self.cancel.cancelled() => return,
                    _ = tick.tick() => self.flush_persisted().await,
                }
            }
        })
    }

    /// The shutdown's first step: the scheduler, the flusher and the probes in flight are canceled, and the intake
    /// closes, so a request's event or a report that lands later is refused and counted rather than applied after the
    /// last save. Taking the lock is the drain: an update that already holds it finishes before the flag is set.
    pub fn quiesce(&self) {
        self.cancel.cancel();
        self.lock().closed = true;
    }

    /// How many flushes have read their batch. Compiled only under `debug-hooks`, as `router_views` is.
    #[cfg(any(test, feature = "debug-hooks"))]
    pub fn persist_snapshots(&self) -> u64 {
        self.hooks.persist_snapshots.load(Ordering::SeqCst)
    }

    /// How many flushes have entered, counted before the flush lock. Compiled only under `debug-hooks`.
    #[cfg(any(test, feature = "debug-hooks"))]
    pub fn persist_entries(&self) -> u64 {
        self.hooks.persist_entries.load(Ordering::SeqCst)
    }

    /// Resolves once `entries` flushes have entered and `snapshots` have read their batch. A flush raises the counts
    /// on its own thread, so this needs no timer, which a runtime whose workers wait behind a held save would not
    /// drive. Compiled only under `debug-hooks`.
    #[cfg(any(test, feature = "debug-hooks"))]
    pub async fn persist_reached(&self, entries: u64, snapshots: u64) {
        phoebis_routing::wait_until(
            &self.hooks.persist_progress,
            None,
            || self.persist_entries() >= entries && self.persist_snapshots() >= snapshots,
            || {},
        )
        .await;
    }
}
