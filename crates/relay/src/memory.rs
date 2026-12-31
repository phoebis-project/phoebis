//! The session memory behind `cc_prev_req` and the prompt id: what the relay last saw for a key, session, and
//! agent, held in process as the truth, written behind to the store's tier-2 table and read back from it on a
//! miss, and the per-account latch that remembers which injected field an upstream 400 has already refused.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use phoebis_routing::DAY_MS;
pub use phoebis_store::MemoryKey;
use phoebis_store::{AccountKind, AccountRow, MemoryRecord, MemoryStore, StoreError};

use self::by_seen::BySeen;

/// The default idle bound, also the client's own session expiry default; `sessions.memory_idle_seconds`
/// replaces it.
pub const MEMORY_IDLE_MS: i64 = DAY_MS;
/// Entries held at most; past it the least recently seen entry goes. The overlay an eviction leaves behind is
/// bounded by the same cap in every regime: while the store answers, it asks for a flush the moment it reaches
/// the cap, so a shed there happens only when that flush does not land first; while the store is failing, it
/// sheds its oldest at the cap. So the relay holds at most twice this many records in any regime. Every string
/// an entry holds is bounded on the way in (the key's ids and the model by `identity`, the prompt id by the
/// header's UUID check in `facts`, the upstream's own ids by the response limits), so an entry is a few hundred
/// bytes and the cap bounds memory at a few tens of megabytes on a host that never restarts.
pub const MEMORY_CAP: usize = 65_536;

/// A minute between sweeps is often enough to keep the map from growing unbounded between requests, and rare
/// enough that a purge never costs a hot request its own lock hold.
const PURGE_INTERVAL_MS: i64 = 60_000;

/// The shape a tier-2 record is written in; a reader takes an older version by its number and a newer one as
/// a miss, so a build never reads a shape it does not know.
pub const RECORD_VERSION: u32 = 1;

/// Version 1 of the record: the entry as the map holds it, minus `last_seen`, which is the row's own column.
#[derive(Debug, Default, serde::Deserialize)]
struct RecordV1 {
    #[serde(default)]
    accounts: HashMap<String, AccountRecordV1>,
    #[serde(default)]
    prompt_id: Option<String>,
}

/// The first three members are the `MemoryHolder`. A record of a release up to 0.5.6 has none of them, so its ids are
/// read for no holder.
#[derive(Debug, Default, serde::Deserialize)]
struct AccountRecordV1 {
    #[serde(default)]
    incarnation: Option<u64>,
    #[serde(default)]
    key_generation: Option<u64>,
    #[serde(default)]
    lifecycle_generation: Option<u64>,
    #[serde(default)]
    message_ids: HashMap<String, String>,
    #[serde(default)]
    request_id: Option<String>,
}

/// `RecordV1` borrowed from an entry, so a flush serializes under the memory lock without copying the entry
/// first. The members keep `RecordV1`'s names and order, which every reader decodes by.
#[derive(serde::Serialize)]
struct RecordV1Ref<'a> {
    accounts: HashMap<&'a str, AccountRecordV1Ref<'a>>,
    prompt_id: Option<&'a str>,
}

#[derive(serde::Serialize)]
struct AccountRecordV1Ref<'a> {
    incarnation: Option<u64>,
    key_generation: Option<u64>,
    lifecycle_generation: Option<u64>,
    message_ids: &'a HashMap<String, String>,
    request_id: Option<&'a str>,
}

/// A field or beta the relay inserted on its own; what a 400 rule strips and a latch names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Injected {
    CacheDiagnosisBeta,
    Cch,
    ClientRequestId,
    Diagnostics,
    ExtendedTtlBeta,
    FirstPartyRequestClass,
    PrevReq,
    PromptId,
    ThinkingBindingBeta,
    ToolProvenanceBeta,
}

impl Injected {
    /// The text an upstream's 400 names it by.
    pub const fn wire_name(self) -> &'static str {
        match self {
            Injected::CacheDiagnosisBeta => "cache-diagnosis-2026-04-07",
            Injected::Cch => "cch",
            Injected::ClientRequestId => "x-client-request-id",
            Injected::Diagnostics => "diagnostics",
            Injected::ExtendedTtlBeta => "extended-cache-ttl-2025-04-11",
            Injected::FirstPartyRequestClass => "x-claude-1p-request-class",
            Injected::PrevReq => "cc_prev_req",
            Injected::PromptId => "cc_prompt_id",
            Injected::ThinkingBindingBeta => "thinking-binding-controls-2026-08-01",
            Injected::ToolProvenanceBeta => "tool-provenance-2026-10-26",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Previous {
    pub message_id: Option<String>,
    pub request_id: Option<String>,
}

/// Who holds an account id. Behind a change of the holder the account id can stand for another upstream account, which
/// finds no message and no request that the earlier one answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryHolder {
    incarnation: u64,
    key_generation: Option<u64>,
    lifecycle_generation: Option<u64>,
}

impl MemoryHolder {
    /// An API key's generation starts at 1 again behind a disconnect, which raises the lifecycle generation, so the
    /// two together name the key. An OAuth account keeps its identity for its whole incarnation while each refresh
    /// moves its credential generation, so its holder is the incarnation alone.
    pub fn of(account: &AccountRow, credential_generation: u64) -> MemoryHolder {
        let api_key = account.kind == AccountKind::ApiKey;
        MemoryHolder {
            incarnation: account.incarnation,
            key_generation: api_key.then_some(credential_generation),
            lifecycle_generation: api_key.then_some(account.lifecycle_generation),
        }
    }
}

struct AccountMemory {
    /// `None` for a restored record that names no holder.
    holder: Option<MemoryHolder>,
    request_id: Option<String>,
    message_ids: HashMap<String, String>,
}

struct Entry {
    last_seen: i64,
    prompt_id: Option<String>,
    accounts: HashMap<String, AccountMemory>,
}

impl Entry {
    /// The entry's own `last_seen` is the record's, never a flush clock: a save that recovers after an outage
    /// must not stamp an expired entry fresh.
    fn record(&self) -> MemoryRecord {
        let v1 = RecordV1Ref {
            accounts: self
                .accounts
                .iter()
                .map(|(id, a)| {
                    (
                        id.as_str(),
                        AccountRecordV1Ref {
                            incarnation: a.holder.map(|h| h.incarnation),
                            key_generation: a.holder.and_then(|h| h.key_generation),
                            lifecycle_generation: a.holder.and_then(|h| h.lifecycle_generation),
                            message_ids: &a.message_ids,
                            request_id: a.request_id.as_deref(),
                        },
                    )
                })
                .collect(),
            prompt_id: self.prompt_id.as_deref(),
        };
        MemoryRecord {
            record_version: RECORD_VERSION,
            payload: serde_json::to_string(&v1).expect("the record serializes"),
            last_seen: self.last_seen,
        }
    }

    /// `None` for a version this build does not read: the entry starts fresh rather than half-read.
    fn from_record(record: &MemoryRecord, now: i64) -> Option<Entry> {
        if record.record_version != RECORD_VERSION {
            return None;
        }
        let v1: RecordV1 = serde_json::from_str(&record.payload).ok()?;
        Some(Entry {
            last_seen: now,
            prompt_id: v1.prompt_id,
            accounts: v1
                .accounts
                .into_iter()
                .map(|(id, a)| {
                    (
                        id,
                        AccountMemory {
                            holder: a.incarnation.map(|incarnation| MemoryHolder {
                                incarnation,
                                key_generation: a.key_generation,
                                lifecycle_generation: a.lifecycle_generation,
                            }),
                            request_id: a.request_id,
                            message_ids: a.message_ids,
                        },
                    )
                })
                .collect(),
        })
    }
}

struct Latch {
    incarnation: u64,
    revision: u64,
    items: BTreeSet<Injected>,
}

impl Latch {
    fn is_for(&self, account: &AccountRow) -> bool {
        self.incarnation == account.incarnation && self.revision == account.revision
    }
}

struct Inner {
    entries: BySeen<Entry>,
    latches: HashMap<String, Latch>,
    last_purge: i64,
    /// The keys whose store read is in flight, each under a lock the loader holds for the read's duration so a
    /// second caller waits for the first rather than loading beside it. Neither the cap nor the idle bound may
    /// take such a key out of the map: the read started when the key was absent, and an eviction between its
    /// start and its guard is exactly what would let it install its older copy over a newer one that was
    /// written and saved meanwhile.
    loading: HashMap<MemoryKey, Arc<tokio::sync::Mutex<()>>>,
    /// Whether the last save failed. Gates the flush request alone: while true, an overlay at the cap is
    /// already shedding on its own and asking again would only spend a flush that has nothing new to save.
    store_failing: bool,
    /// Bumped by every write; a dirty or a pending entry is filed under the sequence of its latest write, so a
    /// flush that lands after a newer write still knows which write it saved.
    sequence: u64,
    /// The keys changed since their last acknowledged flush, each under the sequence of its latest write.
    dirty: HashMap<MemoryKey, u64>,
    /// A keyed overlay for the entries that left the map with a change unflushed: an eviction or an idle purge
    /// moves the record here rather than losing it, and a write or a read that lands on the same key revives it
    /// before falling back to the map or the disk. Bounded by `cap` in every regime; a shed is counted in
    /// `dropped_pending`.
    pending: BySeen<(MemoryRecord, u64)>,
    /// Records the overlay shed because it was at `cap` when another arrived, whether the store was failing or
    /// a save had not landed yet, since the last time a flush reported them.
    dropped_pending: u64,
    /// Unsaved records retired because they fell past the retention before a save took them; reported once,
    /// at the next successful flush.
    expired_unsaved: u64,
}

/// A map with its recency index, in a module of its own so the rest of `memory` reaches the map only through the
/// writers that move the index with it.
mod by_seen {
    use std::collections::{btree_set, hash_map, BTreeSet, HashMap};

    use super::{Entry, MemoryKey, MemoryRecord};

    pub(super) trait Seen {
        fn last_seen(&self) -> i64;
    }

    impl Seen for Entry {
        fn last_seen(&self) -> i64 {
            self.last_seen
        }
    }

    impl Seen for (MemoryRecord, u64) {
        fn last_seen(&self) -> i64 {
            self.0.last_seen
        }
    }

    /// Each value's `last_seen` beside its key in an ordered set, so the least recently seen values are read from
    /// the front of the set rather than by a walk of the map under the memory lock.
    pub(super) struct BySeen<V> {
        map: HashMap<MemoryKey, V>,
        order: BTreeSet<(i64, MemoryKey)>,
    }

    impl<V: Seen> BySeen<V> {
        pub(super) fn new() -> BySeen<V> {
            BySeen {
                map: HashMap::new(),
                order: BTreeSet::new(),
            }
        }

        pub(super) fn contains_key(&self, key: &MemoryKey) -> bool {
            self.map.contains_key(key)
        }

        pub(super) fn get(&self, key: &MemoryKey) -> Option<&V> {
            self.map.get(key)
        }

        pub(super) fn insert(&mut self, key: MemoryKey, value: V) {
            self.order.insert((value.last_seen(), key.clone()));
            self.map.insert(key, value);
        }

        pub(super) fn iter(&self) -> hash_map::Iter<'_, MemoryKey, V> {
            self.map.iter()
        }

        pub(super) fn len(&self) -> usize {
            self.map.len()
        }

        /// Each key under its `last_seen`, least recently seen first.
        pub(super) fn ordered(&self) -> btree_set::Iter<'_, (i64, MemoryKey)> {
            self.order.iter()
        }

        /// Removes the least recently seen values while `test` holds for their `last_seen`, and answers how many it
        /// removed.
        pub(super) fn pop_oldest_while(&mut self, test: impl Fn(i64) -> bool) -> u64 {
            let mut popped = 0;
            while self.order.first().is_some_and(|(seen, _)| test(*seen)) {
                let (_, key) = self.order.pop_first().expect("first above");
                self.map.remove(&key);
                popped += 1;
            }
            popped
        }

        pub(super) fn remove(&mut self, key: &MemoryKey) -> Option<V> {
            let (held, value) = self.map.remove_entry(key)?;
            self.order.remove(&(value.last_seen(), held));
            Some(value)
        }
    }

    impl BySeen<Entry> {
        /// Raises a resident entry's `last_seen` to `now` with its place in the set, unless it is newer already. The
        /// caller leaves `last_seen` alone through the answer, since the set finds the entry's place by it.
        pub(super) fn raise(&mut self, key: &MemoryKey, now: i64) -> &mut Entry {
            let entry = self.map.get_mut(key).expect("raised only while resident");
            if now > entry.last_seen {
                let place = (entry.last_seen, key.clone());
                self.order.remove(&place);
                self.order.insert((now, place.1));
                entry.last_seen = now;
            }
            entry
        }
    }
}

pub struct SessionMemory {
    inner: Mutex<Inner>,
    cap: usize,
    /// Raised when the overlay reaches the cap with the store answering, so the flusher runs now rather than
    /// at its next tick and the overlay is emptied instead of shedding what it holds.
    flush_wanted: tokio::sync::Notify,
    idle_ms: i64,
    store: Option<Arc<dyn MemoryStore>>,
    retention_ms: i64,
    /// Serializes a snapshot, its save, and its acknowledgement across the periodic task and the shutdown flush,
    /// so two flushes never race and an older snapshot never lands after a newer one.
    flush_lock: std::sync::Mutex<()>,
}

impl SessionMemory {
    pub fn new(cap: usize, idle_ms: i64) -> SessionMemory {
        SessionMemory {
            inner: Mutex::new(Inner {
                entries: BySeen::new(),
                latches: HashMap::new(),
                last_purge: 0,
                loading: HashMap::new(),
                store_failing: false,
                sequence: 0,
                dirty: HashMap::new(),
                pending: BySeen::new(),
                dropped_pending: 0,
                expired_unsaved: 0,
            }),
            cap,
            flush_wanted: tokio::sync::Notify::new(),
            idle_ms,
            store: None,
            retention_ms: i64::MAX,
            flush_lock: std::sync::Mutex::new(()),
        }
    }

    /// Attaches tier 2: a store to read a miss from and write dirty entries behind to, and how long a row is
    /// kept past its last request.
    pub fn with_store(mut self, store: Arc<dyn MemoryStore>, retention_ms: i64) -> SessionMemory {
        self.store = Some(store);
        self.retention_ms = retention_ms;
        self
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn idle_ms(&self) -> i64 {
        self.idle_ms
    }

    /// The admission's one write of the entry: revives a pending record, evicts past the cap, inserts the entry,
    /// raises `last_seen`, marks it dirty for the flush and keeps the prompt id the client's header named, for a
    /// later reader. Nothing the restoration reads comes back: the id on the wire is the header's alone, since a
    /// minted one would be a field the client did not write.
    pub fn touch(&self, key: &MemoryKey, prompt_id: Option<&str>, now: i64) {
        let mut inner = self.inner.lock().unwrap();
        self.purge_held(&mut inner, now);
        let entry = self.resident_entry(&mut inner, key, now);
        if let Some(id) = prompt_id {
            entry.prompt_id = Some(id.to_string());
        }
        self.mark_dirty(&mut inner, key);
    }

    /// What the account's entry holds for `canonical_model`, and nothing where another holder wrote the entry.
    pub fn previous(
        &self,
        key: &MemoryKey,
        account_id: &str,
        holder: MemoryHolder,
        canonical_model: &str,
    ) -> Previous {
        let inner = self.inner.lock().unwrap();
        let Some(account) = inner
            .entries
            .get(key)
            .and_then(|e| e.accounts.get(account_id))
            .filter(|account| account.holder == Some(holder))
        else {
            return Previous::default();
        };
        Previous {
            message_id: account.message_ids.get(canonical_model).cloned(),
            request_id: account.request_id.clone(),
        }
    }

    /// Sets the account's previous request id, or forgets it where `request_id` is `None`, and keeps its message ids.
    /// Reads a missed key through `restore` first, as `write_account` says.
    pub async fn set_request_id(
        &self,
        key: &MemoryKey,
        account_id: &str,
        holder: MemoryHolder,
        request_id: Option<&str>,
        now: i64,
    ) {
        self.write_account(key, account_id, holder, now, |account| {
            account.request_id = request_id.map(str::to_string);
        })
        .await;
    }

    /// Reads a missed key through `restore` first, as `write_account` says.
    pub async fn record_message_id(
        &self,
        key: &MemoryKey,
        account_id: &str,
        holder: MemoryHolder,
        canonical_model: &str,
        message_id: &str,
        now: i64,
    ) {
        self.write_account(key, account_id, holder, now, |account| {
            account
                .message_ids
                .insert(canonical_model.to_string(), message_id.to_string());
        })
        .await;
    }

    /// A resident key is written under the lock that found it. A miss reads the key through `restore` first: the
    /// key may have been evicted and its record saved while the request was upstream, and a write that built a
    /// fresh entry, with no prompt id and none of the session's other accounts, would have the next flush
    /// overwrite the saved record with it.
    async fn write_account(
        &self,
        key: &MemoryKey,
        account_id: &str,
        holder: MemoryHolder,
        now: i64,
        write: impl FnOnce(&mut AccountMemory),
    ) {
        {
            let mut inner = self.inner.lock().unwrap();
            self.purge_held(&mut inner, now);
            if inner.entries.contains_key(key) {
                write(self.account_entry(&mut inner, key, account_id, holder, now));
                self.mark_dirty(&mut inner, key);
                return;
            }
        }
        self.restore(key, now).await;
        let mut inner = self.inner.lock().unwrap();
        self.purge_held(&mut inner, now);
        write(self.account_entry(&mut inner, key, account_id, holder, now));
        self.mark_dirty(&mut inner, key);
    }

    /// Latched against the row the attempt dispatched with, by id, `incarnation`, and `revision`: a label
    /// patch bumps the revision, so an edit A to B to A with no traffic at B still moves it; a delete and a
    /// re-create under the same id moves the incarnation; a restart forgets it, since nothing here is persisted.
    /// Every other account write bumps the revision too (a pause, a rotation, a state flip), which clears the
    /// latch a round early; the cost is one more 400 before it is set again, and never a wrong skip.
    pub fn latch(&self, account: &AccountRow, item: Injected) {
        let mut inner = self.inner.lock().unwrap();
        let fresh = || Latch {
            incarnation: account.incarnation,
            revision: account.revision,
            items: BTreeSet::new(),
        };
        let latch = inner
            .latches
            .entry(account.id.clone())
            .or_insert_with(fresh);
        if !latch.is_for(account) {
            *latch = fresh();
        }
        latch.items.insert(item);
    }

    /// The items the account's latch holds. A late answer for an attempt made under an older row lands nowhere: `latch`
    /// records the row it was given, and `refused` matches the current row's incarnation and revision exactly.
    pub fn refused(&self, account: &AccountRow) -> BTreeSet<Injected> {
        let inner = self.inner.lock().unwrap();
        inner
            .latches
            .get(&account.id)
            .filter(|latch| latch.is_for(account))
            .map(|latch| latch.items.clone())
            .unwrap_or_default()
    }

    /// Drops entries idle past the configured bound. Every write runs it on the lock it already holds, at most once
    /// a minute.
    fn purge_held(&self, inner: &mut Inner, now: i64) {
        if now - inner.last_purge >= PURGE_INTERVAL_MS {
            inner.last_purge = now;
            let idle: Vec<MemoryKey> = inner
                .entries
                .ordered()
                .take_while(|(seen, _)| now - *seen >= self.idle_ms)
                .map(|(_, k)| k)
                .filter(|k| !inner.loading.contains_key(*k))
                .cloned()
                .collect();
            for key in idle {
                self.retire(inner, key);
            }
        }
        self.ask_for_a_flush(inner);
    }

    /// Waits until the overlay wants a flush ahead of the next tick. The flusher selects on this and on its
    /// interval, so an overlay at the cap is written out rather than left to shed records.
    pub async fn flush_wanted(&self) {
        self.flush_wanted.notified().await;
    }

    /// Nothing without a store: a memory with no tier 2 accumulates no overlay to flush.
    fn mark_dirty(&self, inner: &mut Inner, key: &MemoryKey) {
        if self.store.is_none() {
            return;
        }
        file_dirty(inner, key);
        self.ask_for_a_flush(inner);
    }

    /// Called under the lock after anything that may have stashed a record.
    fn ask_for_a_flush(&self, inner: &Inner) {
        if !inner.store_failing && inner.pending.len() >= self.cap {
            self.flush_wanted.notify_one();
        }
    }

    /// The one store read of a request, run by the relay before it reads or writes the key: a tier-1 miss
    /// after a restart or an eviction is filled from the overlay, else from tier 2, before the caller decides
    /// the entry is new. The purge runs first, so an entry the idle bound is about to drop is re-read here
    /// rather than found, dropped by the next writer's purge, and replaced by a fresh one. The store's read
    /// runs on the blocking pool with the map unlocked, so a slow disk stalls this request alone; an entry
    /// that arrived meanwhile wins over the row. A row last seen before the retention is a miss and is left
    /// for the hourly purge.
    pub async fn restore(&self, key: &MemoryKey, now: i64) -> bool {
        let Some(store) = &self.store else {
            return false;
        };
        let (in_flight, mine) = loop {
            let waiter = {
                let mut inner = self.inner.lock().unwrap();
                self.purge_held(&mut inner, now);
                if inner.entries.contains_key(key) || self.revive_pending(&mut inner, key, now) {
                    return true;
                }
                match inner.loading.get(key) {
                    Some(lock) => lock.clone(),
                    None => {
                        let lock = Arc::new(tokio::sync::Mutex::new(()));
                        let held = lock.clone().try_lock_owned().expect("a fresh lock");
                        inner.loading.insert(key.clone(), lock.clone());
                        break (held, lock);
                    }
                }
            };
            // Another caller is loading this key: wait for it, then look again rather than load beside it.
            drop(waiter.lock().await);
        };
        // Removed on every exit, the client's abort included: a mark left behind would exempt the key from
        // eviction and purge for the process lifetime. The guard is the one remover, and it removes the mark
        // it placed and no other: a later loader may hold the key by the time this one unwinds.
        let mark = LoadingMark {
            memory: self,
            key,
            mine,
            armed: true,
        };
        let loaded = self.load_entry(store.clone(), key, now).await;
        let resident = {
            let mut inner = self.inner.lock().unwrap();
            // The lock is held, so nothing else can act on the key in between.
            mark.remove(&mut inner);
            match loaded {
                Some(entry)
                    if !inner.entries.contains_key(key) && !inner.pending.contains_key(key) =>
                {
                    self.install(&mut inner, key, entry);
                    // Dirty from the install: an eviction before the write that follows then stashes the
                    // entry rather than dropping it, at the cost of one unchanged record in the next flush.
                    self.mark_dirty(&mut inner, key);
                    true
                }
                _ => inner.entries.contains_key(key),
            }
        };
        drop(in_flight);
        resident
    }

    /// The store's record for `key` as an entry: `None` for a miss, a row this build cannot read, a row past
    /// the retention (left for the hourly purge), or a read that failed.
    async fn load_entry(
        &self,
        store: Arc<dyn MemoryStore>,
        key: &MemoryKey,
        now: i64,
    ) -> Option<Entry> {
        let wanted = key.clone();
        let record = match tokio::task::spawn_blocking(move || store.load(&wanted)).await {
            Ok(Ok(Some(record))) => record,
            Ok(Ok(None)) => return None,
            Ok(Err(e)) => {
                tracing::warn!(%e, "the session memory's store could not be read");
                return None;
            }
            Err(e) => {
                tracing::warn!(%e, "the session memory's read did not finish");
                return None;
            }
        };
        if expired(record.last_seen, now, self.retention_ms) {
            return None;
        }
        Entry::from_record(&record, now)
    }

    /// What a flush writes: every overlay record under the sequence it left the map at, and every dirty entry
    /// as a record under the sequence of its latest write, each carrying the `last_seen` of the entry itself
    /// rather than the flush's clock, so saves that fail for longer than the retention and then recover write
    /// no expired entry back under a fresh timestamp. A record already past the retention is retired here
    /// rather than left out: it names a session the read-through would miss, and a record nothing will ever
    /// save has no business in the overlay. Nothing else is removed here; `acknowledge` does that once the
    /// save has landed.
    pub fn snapshot_dirty(&self, now: i64) -> Vec<(MemoryKey, MemoryRecord, u64)> {
        let mut guard = self.inner.lock().unwrap();
        let inner = &mut *guard;
        inner.expired_unsaved += inner
            .pending
            .pop_oldest_while(|seen| expired(seen, now, self.retention_ms));
        let entries = &inner.entries;
        let before = inner.dirty.len();
        inner.dirty.retain(|key, _| {
            !entries
                .get(key)
                .is_some_and(|entry| expired(entry.last_seen, now, self.retention_ms))
        });
        inner.expired_unsaved += (before - inner.dirty.len()) as u64;
        let mut out: Vec<(MemoryKey, MemoryRecord, u64)> = inner
            .pending
            .iter()
            .map(|(key, (record, sequence))| (key.clone(), record.clone(), *sequence))
            .collect();
        for (key, sequence) in &inner.dirty {
            if let Some(entry) = inner.entries.get(key) {
                out.push((key.clone(), entry.record(), *sequence));
            }
        }
        out
    }

    /// Retires what a successful save carried: a key leaves `dirty` only while its sequence is the saved one
    /// (a write since the snapshot keeps it dirty), and leaves the overlay only while the record there is the
    /// saved one (a record `restore` moved back is no longer pending).
    pub fn acknowledge(&self, saved: &[(MemoryKey, u64)]) {
        let mut inner = self.inner.lock().unwrap();
        for (key, sequence) in saved {
            if inner.dirty.get(key) == Some(sequence) {
                inner.dirty.remove(key);
            }
            if inner.pending.get(key).is_some_and(|(_, s)| s == sequence) {
                inner.pending.remove(key);
            }
        }
    }

    /// A snapshot, its save, and the acknowledgement, on the blocking pool under one lock: two flushes at
    /// once could otherwise persist an older snapshot after a newer one, and a flush whose caller is aborted
    /// still runs to its end, so the shutdown's flush queues behind it rather than racing it. A failed save
    /// logs and leaves everything for the next flush.
    pub async fn flush(self: &Arc<Self>, now: i64) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let memory = self.clone();
        let flushed = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            // A panic inside a flush leaves the lock poisoned; taking the guard anyway keeps every later
            // flush working, since the lock orders flushes and guards no invariant of its own.
            let _flushing = memory
                .flush_lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let batch = memory.snapshot_dirty(now);
            if batch.is_empty() {
                // Nothing to save is not a failure: the regime flag would otherwise outlive the outage
                // that set it once every unsaved record has expired.
                memory.inner.lock().unwrap().store_failing = false;
                return Ok(());
            }
            let records: Vec<(MemoryKey, MemoryRecord)> = batch
                .iter()
                .map(|(key, record, _)| (key.clone(), record.clone()))
                .collect();
            // The overlay reads this to decide whether it may shed a record, so it is set from the save
            // itself rather than from the outcome below, which an empty batch also reaches.
            if let Err(e) = store.save(&records) {
                memory.inner.lock().unwrap().store_failing = true;
                return Err(e);
            }
            memory.inner.lock().unwrap().store_failing = false;
            let saved: Vec<(MemoryKey, u64)> = batch
                .into_iter()
                .map(|(key, _, sequence)| (key, sequence))
                .collect();
            memory.acknowledge(&saved);
            // Reported once, on the recovery that follows a streak: an outage that neither drops nor
            // expires anything stays silent here, and one that does says so exactly once rather than on
            // every later flush. Kept out of the empty-batch return above: a flush with nothing to save has
            // not recovered anything yet to report.
            let (dropped, expired) = {
                let mut inner = memory.inner.lock().unwrap();
                (
                    std::mem::take(&mut inner.dropped_pending),
                    std::mem::take(&mut inner.expired_unsaved),
                )
            };
            if dropped > 0 || expired > 0 {
                tracing::warn!(
                    dropped,
                    expired,
                    "the session memory's overlay lost records: shed at the cap, or expired before a save \
                     took them"
                );
            }
            Ok(())
        })
        .await;
        match flushed {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                let dropped = self.inner.lock().unwrap().dropped_pending;
                tracing::warn!(
                    %e,
                    dropped,
                    "the session memory could not be flushed, so its changes wait for the next flush"
                );
            }
            Err(e) => tracing::warn!(%e, "the session memory's flush did not finish"),
        }
    }

    /// Drops the store's rows last seen before the retention, on the blocking pool.
    pub async fn purge_store(self: &Arc<Self>, now: i64) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let mark = now.saturating_sub(self.retention_ms);
        match tokio::task::spawn_blocking(move || store.purge(mark)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::warn!(%e, "the session memory's rows could not be purged"),
            Err(e) => tracing::warn!(%e, "the session memory's purge did not finish"),
        }
    }
}

/// Removes a key's loading mark, on drop when a `restore` future is dropped mid-read and under the caller's
/// lock on the normal path. It removes only the mark it placed: another loader may have marked the key since.
struct LoadingMark<'a> {
    memory: &'a SessionMemory,
    key: &'a MemoryKey,
    mine: Arc<tokio::sync::Mutex<()>>,
    armed: bool,
}

impl LoadingMark<'_> {
    /// The normal exit, under a lock the caller already holds (the drop path would take it again).
    fn remove(mut self, inner: &mut Inner) {
        self.armed = false;
        Self::remove_if_mine(inner, self.key, &self.mine);
    }

    fn remove_if_mine(inner: &mut Inner, key: &MemoryKey, mine: &Arc<tokio::sync::Mutex<()>>) {
        if inner
            .loading
            .get(key)
            .is_some_and(|current| Arc::ptr_eq(current, mine))
        {
            inner.loading.remove(key);
        }
    }
}

impl Drop for LoadingMark<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut inner = self.memory.inner.lock().unwrap();
        Self::remove_if_mine(&mut inner, self.key, &self.mine);
        self.memory.ask_for_a_flush(&inner);
    }
}

/// Whether a row last seen at `last_seen` has fallen behind `now` by more than `retention_ms`: the one
/// retention comparison every read-through, snapshot, and revive path judges a record by.
fn expired(last_seen: i64, now: i64, retention_ms: i64) -> bool {
    last_seen < now.saturating_sub(retention_ms)
}

fn file_dirty(inner: &mut Inner, key: &MemoryKey) {
    inner.sequence += 1;
    inner.dirty.insert(key.clone(), inner.sequence);
}

impl SessionMemory {
    /// The key's entry in the map, revived from the overlay or inserted fresh when absent, its `last_seen` raised
    /// to `now`. A revived entry keeps the prompt id its record carried. The revival runs ahead of the eviction,
    /// so a write landing on a key evicted moments earlier continues that record rather than racing it to the
    /// store with a fresh one.
    fn resident_entry<'a>(&self, inner: &'a mut Inner, key: &MemoryKey, now: i64) -> &'a mut Entry {
        if !inner.entries.contains_key(key) && !self.revive_pending(inner, key, now) {
            self.install(
                inner,
                key,
                Entry {
                    last_seen: now,
                    prompt_id: None,
                    accounts: HashMap::new(),
                },
            );
        }
        // A write whose stamp was read ahead of its restore can land after a later one. The newer time stands.
        inner.entries.raise(key, now)
    }

    /// The entry for `(key, account_id)`, inserting either level fresh when absent. An entry of another holder is
    /// replaced too, since a kept id would read as the writer's own.
    fn account_entry<'a>(
        &self,
        inner: &'a mut Inner,
        key: &MemoryKey,
        account_id: &str,
        holder: MemoryHolder,
        now: i64,
    ) -> &'a mut AccountMemory {
        let accounts = &mut self.resident_entry(inner, key, now).accounts;
        if accounts
            .get(account_id)
            .is_none_or(|account| account.holder != Some(holder))
        {
            accounts.insert(
                account_id.to_string(),
                AccountMemory {
                    holder: Some(holder),
                    request_id: None,
                    message_ids: HashMap::new(),
                },
            );
        }
        accounts
            .get_mut(account_id)
            .expect("present or inserted above")
    }

    /// An overlay record for `key` back into the map, dirty under a fresh sequence so the next flush writes it
    /// with its new `last_seen`. Answers whether there was one.
    fn revive_pending(&self, inner: &mut Inner, key: &MemoryKey, now: i64) -> bool {
        let Some((record, _)) = inner.pending.get(key) else {
            return false;
        };
        // Judged as the read-through judges a row: an expired record revived here would be written back under
        // a fresh timestamp, which is what the dirty tier's filter exists to prevent.
        if expired(record.last_seen, now, self.retention_ms) {
            inner.pending.remove(key);
            inner.expired_unsaved += 1;
            return false;
        }
        // Decoded before the record leaves the overlay: a payload this build cannot read is an unflushed change
        // that still belongs on disk, and removing it first would drop it for good.
        let Some(entry) = Entry::from_record(record, now) else {
            return false;
        };
        inner.pending.remove(key);
        self.install(inner, key, entry);
        file_dirty(inner, key);
        true
    }

    /// Each insert into the map comes through here, so the eviction ahead of it holds the map at the cap.
    fn install(&self, inner: &mut Inner, key: &MemoryKey, entry: Entry) {
        self.evict_if_full(inner);
        inner.entries.insert(key.clone(), entry);
    }

    /// Past the cap the least recently seen entry leaves the map. One with an unflushed change goes to the
    /// overlay under its sequence rather than being lost. A key whose store read is in flight is never the one
    /// chosen, so the map may hold a few entries past the cap while those reads run.
    fn evict_if_full(&self, inner: &mut Inner) {
        if inner.entries.len() < self.cap {
            return;
        }
        // The walk starts at the least recently seen entry and hashes one key per step, and it steps past a key
        // only while that key's read is in flight, which is rare.
        let oldest = inner
            .entries
            .ordered()
            .map(|(_, k)| k)
            .find(|k| !inner.loading.contains_key(*k))
            .cloned();
        let Some(oldest) = oldest else {
            return;
        };
        self.retire(inner, oldest);
    }

    /// Takes a resident key out of the map. One with an unflushed change goes to the overlay under the sequence of
    /// its latest write rather than being lost.
    fn retire(&self, inner: &mut Inner, key: MemoryKey) {
        let entry = inner
            .entries
            .remove(&key)
            .expect("just found under the lock");
        if let Some(sequence) = inner.dirty.remove(&key) {
            let record = entry.record();
            self.stash_pending(inner, key, record, sequence);
        }
    }

    /// Inserts an overlay record. The overlay is held at `cap` in every regime: whichever record has the smallest
    /// `last_seen` goes, the new arrival included, since that is the one the idle purge would have shed first, and
    /// it is counted so a later flush can say how much was lost. While the store answers, the flusher is asked for
    /// a flush the moment the overlay reaches the cap, so a shed there means a save that hung or failed.
    fn stash_pending(
        &self,
        inner: &mut Inner,
        key: MemoryKey,
        record: MemoryRecord,
        sequence: u64,
    ) {
        if inner.pending.len() >= self.cap {
            inner.dropped_pending += 1;
            let oldest = match inner.pending.ordered().next() {
                Some((seen, oldest_key)) if *seen <= record.last_seen => oldest_key.clone(),
                _ => return,
            };
            inner.pending.remove(&oldest);
        }
        inner.pending.insert(key, (record, sequence));
    }
}

/// Draws 128 bits from `rand::random` and hands them to the oauth crate's formatter, which stamps them as a version 4
/// UUID.
pub(crate) fn uuid_v4() -> String {
    phoebis_oauth::random::uuid_v4_of(rand::random())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};
    use std::time::Duration;

    use phoebis_store::{AccountKind, AccountRow};

    /// A store over a map, with the seams the flush and read tests need: a save that fails once, and a load
    /// or a save that waits on a barrier, each taken once.
    #[derive(Default)]
    struct MapStore {
        rows: Mutex<HashMap<MemoryKey, MemoryRecord>>,
        fail_next_save: AtomicBool,
        hold_load: Mutex<Option<Arc<Barrier>>>,
        hold_save: Mutex<Option<Arc<Barrier>>>,
        loads_started: AtomicUsize,
        saves_started: AtomicUsize,
    }

    impl MemoryStore for MapStore {
        fn load(&self, key: &MemoryKey) -> Result<Option<MemoryRecord>, StoreError> {
            self.loads_started.fetch_add(1, Ordering::SeqCst);
            // The row is read before the hold, so a held read answers with what was there when it started,
            // which is what a slow store does and what a test about a stale copy needs.
            let row = self.rows.lock().unwrap().get(key).cloned();
            let held = self.hold_load.lock().unwrap().take();
            if let Some(barrier) = held {
                barrier.wait();
            }
            Ok(row)
        }

        fn save(&self, records: &[(MemoryKey, MemoryRecord)]) -> Result<(), StoreError> {
            self.saves_started.fetch_add(1, Ordering::SeqCst);
            if self.fail_next_save.swap(false, Ordering::SeqCst) {
                return Err(StoreError::Locked);
            }
            let held = self.hold_save.lock().unwrap().take();
            if let Some(barrier) = held {
                barrier.wait();
            }
            let mut rows = self.rows.lock().unwrap();
            for (key, record) in records {
                rows.insert(key.clone(), record.clone());
            }
            Ok(())
        }

        fn purge(&self, older_than: i64) -> Result<usize, StoreError> {
            let mut rows = self.rows.lock().unwrap();
            let before = rows.len();
            rows.retain(|_, r| r.last_seen >= older_than);
            Ok(before - rows.len())
        }
    }

    /// The holder of the cases that are about another part of the memory. Its members differ, so a restored record
    /// that mixes two of them up reads as another holder's.
    const HOLDER: MemoryHolder = MemoryHolder {
        incarnation: 1,
        key_generation: Some(2),
        lifecycle_generation: Some(3),
    };

    /// A version-1 record over one account, the shape `set_request_id` and `touch` would have written.
    fn seeded(request_id: &str, prompt_id: Option<&str>, last_seen: i64) -> MemoryRecord {
        let message_ids = HashMap::new();
        let v1 = RecordV1Ref {
            accounts: HashMap::from([(
                "acct",
                AccountRecordV1Ref {
                    incarnation: Some(HOLDER.incarnation),
                    key_generation: HOLDER.key_generation,
                    lifecycle_generation: HOLDER.lifecycle_generation,
                    message_ids: &message_ids,
                    request_id: Some(request_id),
                },
            )]),
            prompt_id,
        };
        MemoryRecord {
            record_version: RECORD_VERSION,
            payload: serde_json::to_string(&v1).expect("the record serializes"),
            last_seen,
        }
    }

    fn request_id_of(store: &MapStore, key: &MemoryKey) -> Option<String> {
        let rows = store.rows.lock().unwrap();
        let record = rows.get(key)?;
        let v1: RecordV1 = serde_json::from_str(&record.payload).ok()?;
        v1.accounts.get("acct").and_then(|a| a.request_id.clone())
    }

    fn prompt_id_of(store: &MapStore, key: &MemoryKey) -> Option<String> {
        let rows = store.rows.lock().unwrap();
        let record = rows.get(key)?;
        let v1: RecordV1 = serde_json::from_str(&record.payload).ok()?;
        v1.prompt_id
    }

    fn key(session: &str) -> MemoryKey {
        MemoryKey::for_session("k", 1, session, "main")
    }

    fn unsaved_keys(mem: &SessionMemory, now: i64) -> HashSet<MemoryKey> {
        mem.snapshot_dirty(now)
            .into_iter()
            .map(|(k, _, _)| k)
            .collect()
    }

    fn row(incarnation: u64, revision: u64) -> AccountRow {
        AccountRow {
            incarnation,
            revision,
            ..AccountRow::for_tests("acct", AccountKind::Oauth)
        }
    }

    #[tokio::test]
    async fn the_cap_evicts_the_least_recently_seen_entry() {
        let mem = SessionMemory::new(2, MEMORY_IDLE_MS);
        let (a, b, c) = (key("a"), key("b"), key("c"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        mem.touch(&b, None, 2_000);
        // A third entry past the cap evicts `a`, the least recently seen of the two held.
        mem.touch(&c, None, 3_000);
        mem.touch(&a, None, 4_000);
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None,
            "the evicted turn was forgotten, so the id written before the eviction is gone"
        );
    }

    #[tokio::test]
    async fn the_cap_evicts_by_the_latest_sight_so_an_entry_seen_again_stays() {
        let mem = SessionMemory::new(2, MEMORY_IDLE_MS);
        let (a, b, c) = (key("a"), key("b"), key("c"));
        mem.touch(&a, None, 1_000);
        mem.touch(&b, None, 2_000);
        // Seen again after `b`, so `b` is the least recently seen of the two held when `c` arrives.
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 3_000)
            .await;
        mem.touch(&c, None, 4_000);
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_a"),
            "the cap took b and kept a"
        );
    }

    #[tokio::test]
    async fn the_purge_drops_an_entry_idle_past_the_bound() {
        let mem = SessionMemory::new(10, MEMORY_IDLE_MS);
        let a = key("a");
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 0)
            .await;
        // The second call must clear both gates: the idle bound itself, and PURGE_INTERVAL_MS since the
        // sweep only runs once a minute, so it lands at their sum rather than at the idle bound alone.
        mem.touch(&a, None, MEMORY_IDLE_MS + PURGE_INTERVAL_MS);
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None,
            "an entry idle the whole bound is purged once the once-a-minute sweep next runs"
        );

        // An idle bound far shorter than PURGE_INTERVAL_MS still waits on the sweep: the entry is stale
        // well before the sweep runs, but the sweep, not the bound, decides when it is dropped.
        let custom = SessionMemory::new(10, 1_000);
        custom
            .set_request_id(&a, "acct", HOLDER, Some("req_a"), 0)
            .await;
        custom.touch(&a, None, PURGE_INTERVAL_MS + 1_000);
        assert_eq!(
            custom.previous(&a, "acct", HOLDER, "claude-sonnet-4-5").request_id,
            None,
            "a 1-second bound is enforced only once the 60-second sweep gate opens, at 60_000 + 1_000"
        );
    }

    #[tokio::test]
    async fn touch_writes_the_headers_prompt_id_onto_the_entry() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let a = key("a");
        mem.touch(&a, Some("p-1"), 1_000);
        mem.flush(1_000).await;
        assert_eq!(prompt_id_of(&store, &a).as_deref(), Some("p-1"));
        mem.touch(&a, Some("p-2"), 2_000);
        mem.flush(2_000).await;
        assert_eq!(
            prompt_id_of(&store, &a).as_deref(),
            Some("p-2"),
            "a later header names the turn that is current"
        );
    }

    #[tokio::test]
    async fn touch_without_a_header_leaves_the_entrys_prompt_id_as_it_was_and_mints_nothing() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b) = (key("a"), key("b"));
        mem.touch(&a, None, 1_000);
        mem.flush(1_000).await;
        assert!(
            store.rows.lock().unwrap().contains_key(&a),
            "the entry is written all the same"
        );
        assert_eq!(prompt_id_of(&store, &a), None, "and holds no id");
        mem.touch(&b, Some("p-1"), 1_000);
        mem.touch(&b, None, 2_000);
        mem.flush(2_000).await;
        assert_eq!(
            prompt_id_of(&store, &b).as_deref(),
            Some("p-1"),
            "a request without the header leaves the turn's id in place"
        );
    }

    #[test]
    fn a_latch_is_refused_only_for_the_row_it_was_set_with() {
        let mem = SessionMemory::new(10, MEMORY_IDLE_MS);
        let account = row(1, 1);
        mem.latch(&account, Injected::Cch);
        assert!(mem.refused(&account).contains(&Injected::Cch));
        assert!(
            !mem.refused(&account).contains(&Injected::PromptId),
            "a different item was never latched"
        );
        assert!(
            !mem.refused(&row(1, 2)).contains(&Injected::Cch),
            "a later revision clears the latch"
        );
        assert!(
            !mem.refused(&row(2, 1)).contains(&Injected::Cch),
            "a different incarnation clears the latch"
        );
    }

    #[tokio::test]
    async fn previous_is_isolated_per_account() {
        let mem = SessionMemory::new(10, MEMORY_IDLE_MS);
        let a = key("s");
        mem.set_request_id(&a, "acct-a", HOLDER, Some("req_a"), 1_000)
            .await;
        mem.set_request_id(&a, "acct-b", HOLDER, Some("req_b"), 1_000)
            .await;
        assert_eq!(
            mem.previous(&a, "acct-a", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_a")
        );
        assert_eq!(
            mem.previous(&a, "acct-b", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_b")
        );
        assert_eq!(
            mem.previous(&a, "acct-c", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None
        );
    }

    #[tokio::test]
    async fn an_id_is_not_read_under_the_accounts_next_incarnation() {
        let mem = SessionMemory::new(10, MEMORY_IDLE_MS);
        let a = key("a");
        let (first, next) = (
            MemoryHolder::of(&row(1, 1), 1),
            MemoryHolder::of(&row(2, 1), 1),
        );
        mem.set_request_id(&a, "acct", first, Some("req_a"), 1_000)
            .await;
        let refreshed = MemoryHolder::of(&row(1, 1), 2);
        assert_eq!(
            mem.previous(&a, "acct", refreshed, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_a"),
            "a token refresh keeps the incarnation's ids"
        );
        assert_eq!(
            mem.previous(&a, "acct", next, "claude-sonnet-4-5"),
            Previous::default()
        );
        mem.record_message_id(&a, "acct", next, "claude-sonnet-4-5", "msg_b", 2_000)
            .await;
        assert_eq!(
            mem.previous(&a, "acct", next, "claude-sonnet-4-5"),
            Previous {
                message_id: Some("msg_b".into()),
                request_id: None,
            },
            "the next incarnation's own write leaves the earlier request id behind"
        );
    }

    #[tokio::test]
    async fn an_id_is_not_read_under_the_next_key_of_an_api_key_account() {
        let mem = SessionMemory::new(10, MEMORY_IDLE_MS);
        let a = key("a");
        let account = AccountRow::for_tests("acct", AccountKind::ApiKey);
        let first = MemoryHolder::of(&account, 1);
        mem.set_request_id(&a, "acct", first, Some("req_a"), 1_000)
            .await;
        assert_eq!(
            mem.previous(&a, "acct", first, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_a")
        );
        assert_eq!(
            mem.previous(
                &a,
                "acct",
                MemoryHolder::of(&account, 2),
                "claude-sonnet-4-5"
            ),
            Previous::default()
        );
    }

    #[tokio::test]
    async fn an_id_is_not_read_behind_a_disconnect_and_a_new_key() {
        let mem = SessionMemory::new(10, MEMORY_IDLE_MS);
        let a = key("a");
        let account = AccountRow::for_tests("acct", AccountKind::ApiKey);
        let reconnected = AccountRow {
            lifecycle_generation: 2,
            ..account.clone()
        };
        let first = MemoryHolder::of(&account, 1);
        mem.set_request_id(&a, "acct", first, Some("req_a"), 1_000)
            .await;
        assert_eq!(
            mem.previous(&a, "acct", first, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_a")
        );
        assert_eq!(
            mem.previous(
                &a,
                "acct",
                MemoryHolder::of(&reconnected, 1),
                "claude-sonnet-4-5"
            ),
            Previous::default()
        );
    }

    #[tokio::test]
    async fn a_write_marks_the_entry_dirty_and_a_flush_takes_it_once() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let a = key("a");
        mem.set_request_id(&a, "acct", HOLDER, Some("req"), 1_000)
            .await;
        let batch = mem.snapshot_dirty(1_000);
        assert_eq!(batch.len(), 1);
        let v1: RecordV1 = serde_json::from_str(&batch[0].1.payload).unwrap();
        assert_eq!(
            v1.accounts.get("acct").and_then(|a| a.request_id.clone()),
            Some("req".to_string())
        );
        mem.flush(1_000).await;
        assert_eq!(request_id_of(&store, &a).as_deref(), Some("req"));
        assert!(mem.snapshot_dirty(1_000).is_empty());
    }

    #[tokio::test]
    async fn an_evicted_entry_with_an_unflushed_change_is_pending_for_the_next_flush() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b) = (key("a"), key("b"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        mem.touch(&b, None, 2_000);
        let keys = unsaved_keys(&mem, 2_000);
        assert_eq!(keys, HashSet::from([a, b]));
    }

    #[tokio::test]
    async fn the_overlay_is_bounded_by_the_cap_and_drops_its_oldest_record_while_saves_fail() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(2, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b, c, d, e) = (key("a"), key("b"), key("c"), key("d"), key("e"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        // The refused save is what puts the overlay into the regime that sheds records: nothing lands from
        // here on, which is the state a store that stays down leaves behind, one eviction at a time.
        store.fail_next_save.store(true, Ordering::SeqCst);
        mem.flush(1_000).await;
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 2_000)
            .await;
        mem.set_request_id(&c, "acct", HOLDER, Some("req_c"), 3_000)
            .await; // evicts a into the overlay
        mem.set_request_id(&d, "acct", HOLDER, Some("req_d"), 4_000)
            .await; // evicts b into the overlay
        mem.set_request_id(&e, "acct", HOLDER, Some("req_e"), 5_000)
            .await; // evicts c. The overlay is full, a is dropped
        let unsaved = unsaved_keys(&mem, 5_000);
        assert_eq!(
            unsaved,
            HashSet::from([b, c, d, e]),
            "beside the map's d and e the overlay holds b and c: it never grows past the cap while the store \
             is failing, and the oldest last_seen left first"
        );
        assert_eq!(mem.inner.lock().unwrap().dropped_pending, 1);
    }

    #[tokio::test]
    async fn expired_records_leave_the_overlay_and_the_dirty_set_at_the_flush_that_skips_them() {
        let store = Arc::new(MapStore::default());
        let mem = Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), 1_000));
        let (a, b) = (key("a"), key("b"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        store.fail_next_save.store(true, Ordering::SeqCst);
        mem.flush(1_000).await;
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 1_500)
            .await; // evicts a into the overlay
                    // Past the retention for both: the flush that leaves them out also retires them.
        mem.flush(5_000).await;
        let inner = mem.inner.lock().unwrap();
        assert!(
            inner.pending.len() == 0,
            "the expired overlay record was retired"
        );
        assert!(
            inner.dirty.is_empty(),
            "the expired dirty entry was retired"
        );
        assert!(
            !inner.store_failing,
            "an empty batch after a refused save clears the flag"
        );
        assert_eq!(inner.expired_unsaved, 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_save_bounds_the_overlay_at_the_cap() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b, c, d) = (key("a"), key("b"), key("c"), key("d"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        let gate = Arc::new(Barrier::new(2));
        *store.hold_save.lock().unwrap() = Some(gate.clone());
        let held = tokio::spawn({
            let mem = mem.clone();
            async move { mem.flush(1_000).await }
        });
        fake_upstream::wait_for(Duration::from_secs(5), || {
            (store.saves_started.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await;
        // The save is parked with the store answering nothing; evictions keep arriving.
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 2_000)
            .await; // evicts a
        mem.set_request_id(&c, "acct", HOLDER, Some("req_c"), 3_000)
            .await; // evicts b. The overlay is at the cap, a is shed
        mem.set_request_id(&d, "acct", HOLDER, Some("req_d"), 4_000)
            .await; // evicts c. `b` is shed
                    // Captured before the barrier releases: the parked save thread waits on `gate` for a second party
                    // that must arrive whether or not the assertion below holds, or the runtime's drop hangs forever
                    // joining a blocking thread nothing would release.
        let unsaved = unsaved_keys(&mem, 4_000);
        let dropped = mem.inner.lock().unwrap().dropped_pending;
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), held)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            unsaved,
            HashSet::from([c, d]),
            "beside the map's d the overlay holds c alone: it never grows past the cap while a save hangs"
        );
        assert_eq!(dropped, 2);
    }

    #[tokio::test]
    async fn an_overlay_record_past_the_retention_is_not_revived() {
        let store = Arc::new(MapStore::default());
        let mem = Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), 1_000));
        let (a, b) = (key("a"), key("b"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_old"), 0)
            .await;
        store.fail_next_save.store(true, Ordering::SeqCst);
        mem.flush(0).await;
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 5_000)
            .await; // evicts a into the overlay
        mem.restore(&a, 5_000).await;
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None
        );
        // Taken inside a's retention, so the snapshot retires nothing itself and lists a only if the restore left it
        // in the overlay.
        let unsaved = unsaved_keys(&mem, 1_000);
        assert_eq!(
            unsaved,
            HashSet::from([b]),
            "the expired record left the overlay"
        );
        assert_eq!(mem.inner.lock().unwrap().expired_unsaved, 1);
    }

    #[tokio::test]
    async fn a_healthy_store_keeps_every_evicted_record_and_the_overlay_asks_for_its_flush() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(2, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b, c, d) = (key("a"), key("b"), key("c"), key("d"));
        // Four sessions at a cap of two: c evicts a, d evicts b, and the overlay holds what the store has not
        // taken yet, reaching the cap and asking for its own flush, rather than shedding either record.
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 2_000)
            .await;
        mem.set_request_id(&c, "acct", HOLDER, Some("req_c"), 3_000)
            .await; // evicts a into the overlay
        mem.set_request_id(&d, "acct", HOLDER, Some("req_d"), 4_000)
            .await; // evicts b into the overlay. The overlay is at the cap
        tokio::time::timeout(Duration::from_secs(5), mem.flush_wanted())
            .await
            .expect("an overlay at the cap asks the flusher for a flush of its own");
        mem.flush(4_000).await;
        assert_eq!(request_id_of(&store, &a).as_deref(), Some("req_a"));
        assert_eq!(request_id_of(&store, &b).as_deref(), Some("req_b"));
        assert_eq!(request_id_of(&store, &c).as_deref(), Some("req_c"));
        assert_eq!(request_id_of(&store, &d).as_deref(), Some("req_d"));
        assert_eq!(mem.inner.lock().unwrap().dropped_pending, 0);
    }

    #[tokio::test]
    async fn a_dirty_entry_past_the_retention_is_not_written_back_when_the_saves_recover() {
        let store = Arc::new(MapStore::default());
        // A retention shorter than the outage, so the entry falls past it while the saves are failing.
        let mem = Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), 1_000));
        let a = key("a");
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        store.fail_next_save.store(true, Ordering::SeqCst);
        mem.flush(1_000).await;
        assert!(
            store.rows.lock().unwrap().is_empty(),
            "the refused save wrote nothing"
        );
        mem.flush(5_000).await;
        assert!(
            store.rows.lock().unwrap().is_empty(),
            "the recovered save leaves out a record whose own last_seen is past the retention"
        );
        let next =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), 1_000));
        next.restore(&a, 5_000).await;
        assert_eq!(
            next.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None,
            "and a read-through after a restart finds nothing for it"
        );
    }

    #[tokio::test]
    async fn a_response_side_write_reads_the_saved_record_before_it_lands() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b) = (key("a"), key("b"));
        mem.touch(&a, Some("p-1"), 1_000);
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        // The one slot goes to another session while a's request is still upstream, and the flush saves what
        // the eviction left in the overlay.
        mem.touch(&b, None, 2_000);
        mem.flush(2_000).await;
        // The write reads the saved record itself before it lands.
        mem.set_request_id(&a, "other", HOLDER, Some("req_other"), 3_000)
            .await;
        mem.flush(3_000).await;
        let rows = store.rows.lock().unwrap();
        let v1: RecordV1 = serde_json::from_str(&rows.get(&a).unwrap().payload).unwrap();
        assert_eq!(
            v1.prompt_id.as_deref(),
            Some("p-1"),
            "the saved turn's prompt id survived the response-side write"
        );
        assert_eq!(
            v1.accounts.get("acct").and_then(|a| a.request_id.clone()),
            Some("req_a".to_string())
        );
        assert_eq!(
            v1.accounts.get("other").and_then(|a| a.request_id.clone()),
            Some("req_other".to_string()),
            "and the write itself landed beside it"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_held_read_never_installs_its_copy_over_a_newer_saved_one() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_old", None, 500));
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(gate.clone());
        let held = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        // The load has the row and is holding it; everything below happens while that read is in flight.
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        mem.touch(&a, None, 2_000);
        mem.set_request_id(&a, "acct", HOLDER, Some("req_new"), 2_000)
            .await;
        mem.flush(2_000).await;
        assert_eq!(request_id_of(&store, &a).as_deref(), Some("req_new"));
        // At a cap of one this write asks for an eviction, and the key whose read is in flight must not be
        // the one it takes: the guard the read runs afterwards would read an absent key as its own to fill.
        mem.set_request_id(&key("b"), "acct", HOLDER, Some("req_b"), 3_000)
            .await;
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), held)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_new"),
            "the older copy the read carried never replaced the newer one"
        );
        mem.flush(4_000).await;
        assert_eq!(
            request_id_of(&store, &a).as_deref(),
            Some("req_new"),
            "and nothing wrote it back to the store"
        );
    }

    #[tokio::test]
    async fn an_evicted_entry_is_read_from_the_overlay_before_the_disk() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_old", None, 500));
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let b = key("b");
        mem.set_request_id(&a, "acct", HOLDER, Some("req_new"), 1_000)
            .await;
        mem.touch(&b, None, 2_000);
        mem.restore(&a, 3_000).await;
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_new"),
            "the overlay answers before the disk is ever read"
        );
        mem.flush(3_000).await;
        assert_eq!(request_id_of(&store, &a).as_deref(), Some("req_new"));
    }

    #[tokio::test]
    async fn a_failed_save_keeps_the_batch_for_the_next_flush() {
        let store = Arc::new(MapStore::default());
        store.fail_next_save.store(true, Ordering::SeqCst);
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b) = (key("a"), key("b"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        mem.touch(&b, None, 2_000);
        mem.flush(2_000).await;
        assert!(
            store.rows.lock().unwrap().is_empty(),
            "the failed save wrote nothing"
        );
        assert_eq!(
            mem.snapshot_dirty(2_000).len(),
            2,
            "the batch waits for the next flush"
        );
        mem.flush(2_000).await;
        assert_eq!(store.rows.lock().unwrap().len(), 2);
        assert!(mem.snapshot_dirty(2_000).is_empty());
    }

    #[tokio::test]
    async fn a_write_after_the_snapshot_keeps_the_key_dirty_past_the_acknowledgement() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let a = key("a");
        mem.set_request_id(&a, "acct", HOLDER, Some("req_1"), 1_000)
            .await;
        let batch = mem.snapshot_dirty(1_000);
        mem.set_request_id(&a, "acct", HOLDER, Some("req_2"), 2_000)
            .await;
        let saved: Vec<(MemoryKey, u64)> = batch.into_iter().map(|(k, _, s)| (k, s)).collect();
        mem.acknowledge(&saved);
        let after = mem.snapshot_dirty(2_000);
        assert_eq!(
            after.len(),
            1,
            "the write since the snapshot keeps the key dirty"
        );
        let v1: RecordV1 = serde_json::from_str(&after[0].1.payload).unwrap();
        assert_eq!(
            v1.accounts.get("acct").and_then(|a| a.request_id.clone()),
            Some("req_2".to_string())
        );
    }

    #[tokio::test]
    async fn a_miss_reads_the_store_and_an_unknown_version_starts_fresh() {
        let store = Arc::new(MapStore::default());
        let (a, b) = (key("a"), key("b"));
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_old", None, 500));
        store.rows.lock().unwrap().insert(
            b.clone(),
            MemoryRecord {
                record_version: RECORD_VERSION + 1,
                payload: "{}".into(),
                last_seen: 500,
            },
        );
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        mem.restore(&a, 1_000).await;
        mem.restore(&b, 1_000).await;
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_old")
        );
        assert_eq!(
            mem.previous(&b, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None,
            "a version this build does not know starts fresh rather than half-read"
        );
    }

    #[tokio::test]
    async fn a_restored_record_without_a_holder_is_read_for_none_and_replaced_at_the_first_write() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        // The record of a release up to 0.5.6, which names no holder.
        store.rows.lock().unwrap().insert(
            a.clone(),
            MemoryRecord {
                record_version: RECORD_VERSION,
                payload: r#"{"accounts":{"acct":{"message_ids":{"claude-sonnet-4-5":"msg_a"},"request_id":"req_a"}},"prompt_id":null}"#
                    .into(),
                last_seen: 500,
            },
        );
        let mem = Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store, i64::MAX));
        assert!(mem.restore(&a, 1_000).await, "the record decodes");
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5"),
            Previous::default()
        );
        mem.record_message_id(&a, "acct", HOLDER, "claude-sonnet-4-5", "msg_b", 2_000)
            .await;
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5"),
            Previous {
                message_id: Some("msg_b".into()),
                request_id: None,
            },
            "the holder's own write leaves the record's request id behind"
        );
    }

    #[tokio::test]
    async fn a_restored_entry_keeps_its_prompt_id_until_a_header_names_another() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req", Some("p-old"), 500));
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        mem.restore(&a, 1_000).await;
        mem.touch(&a, None, 1_000);
        mem.flush(1_000).await;
        assert_eq!(prompt_id_of(&store, &a).as_deref(), Some("p-old"));
        mem.touch(&a, Some("p-new"), 2_000);
        mem.flush(2_000).await;
        assert_eq!(
            prompt_id_of(&store, &a).as_deref(),
            Some("p-new"),
            "a header's id replaces the restored one"
        );
    }

    #[tokio::test]
    async fn a_record_at_the_retention_bound_is_restored_and_one_a_millisecond_older_is_not() {
        let store = Arc::new(MapStore::default());
        let (at_bound, older) = (key("at"), key("older"));
        store
            .rows
            .lock()
            .unwrap()
            .insert(at_bound.clone(), seeded("req_at", None, 4_000));
        store
            .rows
            .lock()
            .unwrap()
            .insert(older.clone(), seeded("req_older", None, 3_999));
        let mem = Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), 1_000));
        mem.restore(&at_bound, 5_000).await;
        mem.restore(&older, 5_000).await;
        assert_eq!(
            mem.previous(&at_bound, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_at"),
            "a row last seen exactly the retention ago is still inside it"
        );
        assert_eq!(
            mem.previous(&older, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None,
            "one millisecond older is past it"
        );
        assert!(
            store.rows.lock().unwrap().contains_key(&older),
            "the read leaves the row for the hourly purge rather than dropping it itself"
        );
    }

    #[tokio::test]
    async fn an_overlay_record_the_build_cannot_decode_is_kept_and_still_flushed() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let a = key("a");
        let stashed = MemoryRecord {
            record_version: RECORD_VERSION,
            payload: "{".into(),
            last_seen: 1_000,
        };
        mem.inner
            .lock()
            .unwrap()
            .pending
            .insert(a.clone(), (stashed.clone(), 1));
        // The read that follows an eviction reaches the overlay first, and this record does not decode.
        mem.restore(&a, 2_000).await;
        assert!(
            mem.inner.lock().unwrap().pending.contains_key(&a),
            "a record that could not be decoded is still an unflushed change"
        );
        mem.flush(2_000).await;
        assert_eq!(
            store.rows.lock().unwrap().get(&a),
            Some(&stashed),
            "and the next flush writes it to the store"
        );
    }

    #[tokio::test]
    async fn the_first_request_past_the_idle_bound_reads_the_persisted_entry() {
        let store = Arc::new(MapStore::default());
        let mem = Arc::new(SessionMemory::new(10, 1_000).with_store(store.clone(), i64::MAX));
        let a = key("a");
        mem.set_request_id(&a, "acct", HOLDER, Some("req_kept"), 0)
            .await;
        mem.flush(0).await;
        // Overwritten after the flush and read only through the store, not the in-process copy: the two
        // would otherwise agree on `req_kept` whether or not the idle purge ever ran.
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_disk", None, 0));
        mem.restore(&a, 61_000).await;
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_disk"),
            "the idle purge drops the in-process entry, and the same read fills it back in from the store"
        );
    }

    #[tokio::test]
    async fn a_flush_in_flight_holds_the_next_one_so_the_newer_record_lands_last() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let a = key("a");
        mem.set_request_id(&a, "acct", HOLDER, Some("req_old"), 1_000)
            .await;
        let gate = Arc::new(Barrier::new(2));
        *store.hold_save.lock().unwrap() = Some(gate.clone());
        let first = tokio::spawn({
            let mem = mem.clone();
            async move { mem.flush(1_000).await }
        });
        fake_upstream::wait_for(Duration::from_secs(5), || {
            (store.saves_started.load(Ordering::SeqCst) == 1).then_some(())
        })
        .await;
        // The first save is at the barrier with the older record; the newer write and the second flush must
        // queue behind it rather than overtake it.
        mem.set_request_id(&a, "acct", HOLDER, Some("req_new"), 2_000)
            .await;
        let second = tokio::spawn({
            let mem = mem.clone();
            async move { mem.flush(2_000).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            store.saves_started.load(Ordering::SeqCst),
            1,
            "the second flush waits on the lock"
        );
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            first.await.unwrap();
            second.await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(request_id_of(&store, &a).as_deref(), Some("req_new"));
        assert!(
            mem.snapshot_dirty(3_000).is_empty(),
            "both flushes were acknowledged"
        );
    }

    #[tokio::test]
    async fn a_blocked_store_read_does_not_stall_the_runtime() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b) = (key("a"), key("b"));
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 1_000)
            .await;
        let gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(gate.clone());
        let blocked = tokio::spawn({
            let mem = mem.clone();
            async move { mem.restore(&a, 1_000).await }
        });
        // The read for `a` is held in the store, and this task still runs on the runtime's one thread with the
        // map free.
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        assert_eq!(
            mem.previous(&b, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_b")
        );
        assert!(!blocked.is_finished(), "the read is still held");
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), blocked)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn a_restored_entry_survives_an_eviction_before_the_write_that_follows() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_a", Some("p-a"), 500));
        let mem =
            Arc::new(SessionMemory::new(1, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        assert!(mem.restore(&a, 1_000).await, "the row was read back");
        mem.touch(&key("b"), None, 2_000); // the one slot goes to b
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a2"), 3_000)
            .await;
        mem.flush(3_000).await;
        let rows = store.rows.lock().unwrap();
        let v1: RecordV1 = serde_json::from_str(&rows.get(&a).unwrap().payload).unwrap();
        assert_eq!(
            v1.prompt_id.as_deref(),
            Some("p-a"),
            "the restored turn was stashed, not dropped"
        );
        assert_eq!(
            v1.accounts.get("acct").and_then(|a| a.request_id.clone()),
            Some("req_a2".into())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_restore_leaves_no_loading_mark_behind() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_a", None, 500));
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(gate.clone());
        let held = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        held.abort(); // the client went away while the read was in flight
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        fake_upstream::wait_for(Duration::from_secs(5), || {
            mem.inner.lock().unwrap().loading.is_empty().then_some(())
        })
        .await;
    }

    #[tokio::test]
    async fn concurrent_restores_of_one_key_read_the_store_once() {
        let store = Arc::new(MapStore::default());
        let a = key("a");
        store
            .rows
            .lock()
            .unwrap()
            .insert(a.clone(), seeded("req_a", None, 500));
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(gate.clone());
        let first = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        let second = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        // On the runtime's one thread the yield runs the second restore up to its wait.
        tokio::task::yield_now().await;
        assert!(!second.is_finished(), "the second waits for the first");
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        assert!(first.await.unwrap());
        assert!(second.await.unwrap());
        assert_eq!(store.loads_started.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_finished_loader_leaves_a_replacement_loaders_mark_in_place() {
        let store = Arc::new(MapStore::default()); // no row for `a`, so every load is a miss
        let a = key("a");
        let mem =
            Arc::new(SessionMemory::new(10, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let first_gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(first_gate.clone());
        let first = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        let second = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        // On the runtime's one thread the yield runs the second loader up to its wait behind the first.
        tokio::task::yield_now().await;
        let second_gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(second_gate.clone());
        tokio::task::spawn_blocking(move || first_gate.wait())
            .await
            .unwrap();
        assert!(!first.await.unwrap(), "a miss");
        // The second loader marked the key on the miss and is held inside its own read; the first loader's
        // guard has dropped by now and must have left that mark alone.
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        assert!(
            mem.inner.lock().unwrap().loading.contains_key(&a),
            "the second load keeps its mark"
        );
        tokio::task::spawn_blocking(move || second_gate.wait())
            .await
            .unwrap();
        assert!(!second.await.unwrap());
        assert!(mem.inner.lock().unwrap().loading.is_empty());
        assert_eq!(store.loads_started.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn last_seen_never_moves_backwards() {
        let mem = SessionMemory::new(2, MEMORY_IDLE_MS);
        let (a, b, c) = (key("a"), key("b"), key("c"));
        mem.set_request_id(&a, "acct", HOLDER, Some("req"), 2_000)
            .await;
        mem.record_message_id(&a, "acct", HOLDER, "claude-sonnet-4-5", "msg", 1_000)
            .await;
        // `b` is last seen at 1_500, between the two writes' instants, so the cap takes `a` only if the late write
        // moved it back.
        mem.touch(&b, None, 1_500);
        mem.touch(&c, None, 3_000);
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req")
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_eviction_skips_the_oldest_key_only_while_its_read_is_in_flight() {
        let store = Arc::new(MapStore::default());
        let mem =
            Arc::new(SessionMemory::new(2, MEMORY_IDLE_MS).with_store(store.clone(), i64::MAX));
        let (a, b, c) = (key("a"), key("b"), key("c"));
        let gate = Arc::new(Barrier::new(2));
        *store.hold_load.lock().unwrap() = Some(gate.clone());
        let held = tokio::spawn({
            let (mem, a) = (mem.clone(), a.clone());
            async move { mem.restore(&a, 1_000).await }
        });
        fake_upstream::wait_for(Duration::from_secs(5), || {
            store.hold_load.lock().unwrap().is_none().then_some(())
        })
        .await;
        // Written while its read is in flight, `a` is the oldest of the two held when `c` arrives.
        mem.touch(&a, None, 1_000);
        mem.set_request_id(&a, "acct", HOLDER, Some("req_a"), 1_000)
            .await;
        mem.set_request_id(&b, "acct", HOLDER, Some("req_b"), 2_000)
            .await;
        mem.set_request_id(&c, "acct", HOLDER, Some("req_c"), 3_000)
            .await;
        tokio::task::spawn_blocking(move || gate.wait())
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), held)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            mem.previous(&a, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id
                .as_deref(),
            Some("req_a"),
            "the loading key stayed"
        );
        assert_eq!(
            mem.previous(&b, "acct", HOLDER, "claude-sonnet-4-5")
                .request_id,
            None,
            "the next oldest left instead"
        );
    }
}
