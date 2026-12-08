//! The admission of an artifact's watch and of an upload: the tokens that keyed page reads and grants handed out, by
//! the key that read each one, and the read of an answer that finds them.

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard};

use axum::http::{header, HeaderMap};
use phoebis_profile::{SocketRow, ARTIFACTS_MCP};
use phoebis_transport::decode::{decoder_into, encoding, SinkDecoder};
use phoebis_transport::response::ResponseHead;

use super::socket::Admitted;
use super::{one_line, plain_path, url_safe};
use crate::ratelimit::rfc3339_millis;

/// The code a socket's `401` carries in its DEBUG line and its published end. No `Failure` holds it.
pub(crate) const SOCKET_TOKEN_UNKNOWN: &str = "socket_token_unknown";

/// The code an upload's `401` carries in its DEBUG line and its published end. No `Failure` holds it.
pub(crate) const UPLOAD_TOKEN_UNKNOWN: &str = "upload_token_unknown";

/// The entries the map holds for each key. A read past it drops the key's oldest.
const KEY_BOUND: usize = 1_024;

/// The longest token the client accepts.
const TOKEN_MAX: usize = 1_024;

/// The decoded bytes the scan keeps across its writes: the member's name, its colon and quotes, a token of the
/// longest size and a little room for the whitespace JSON allows between them.
const WINDOW: usize = 1_100;

/// An entry's shortest and longest life behind its read, in milliseconds, as the client holds a lease.
const LIFE_MIN_MS: i64 = 300_000;
const LIFE_MAX_MS: i64 = 900_000;

/// The names of the members that the scans hand on, each with its quotes: a page's token, and a grant's end and token.
const SYNC_TOKEN: &[u8] = b"\"syncToken\"";
const EXPIRES_AT: &[u8] = b"\"expiresAt\"";
const UPLOAD_TOKEN: &[u8] = b"\"X-Upload-Token\"";

/// The SHA-256 of a token, under which the map stores it, so the router's memory holds no token.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct TokenHash([u8; 32]);

impl TokenHash {
    fn of(token: &str) -> TokenHash {
        TokenHash(crate::credit::digest_of(token))
    }
}

/// One lookup's answer: the identity, and the hash with the stamp its entry was stored under.
pub(crate) struct Entry {
    pub(crate) admitted: Admitted,
    hash: TokenHash,
    stamp: u64,
}

/// Who read a stored token. Private to the map.
enum Readers {
    /// One key: the identity of its latest read, and the key's label as that read took it.
    One { admitted: Admitted, key: String },
    /// Two keys. The entry admits nothing until it ends, whatever reads follow.
    Two,
}

struct Stored {
    ends_at: i64,
    /// The key in whose order the entry stands, the one whose read stored it first.
    owner: KeyId,
    readers: Readers,
    stamp: u64,
}

/// A key as `authenticate_id` reads it: its id and its generation, so a key created again under an id is another.
type KeyId = (String, i64);

fn key_of(admitted: &Admitted) -> KeyId {
    (admitted.key_id.clone(), admitted.key_generation)
}

#[derive(Default)]
struct Tokens {
    entries: HashMap<TokenHash, Stored>,
    /// Each key's hashes in the order they came, the oldest first.
    orders: HashMap<KeyId, VecDeque<TokenHash>>,
    stamps: u64,
    /// The instant of the last sweep of each key's order.
    swept_at: i64,
}

impl Tokens {
    fn stamp(&mut self) -> u64 {
        self.stamps += 1;
        self.stamps
    }

    fn remove(&mut self, hash: TokenHash) {
        let Some(stored) = self.entries.remove(&hash) else {
            return;
        };
        if let Some(order) = self.orders.get_mut(&stored.owner) {
            order.retain(|held| *held != hash);
            if order.is_empty() {
                self.orders.remove(&stored.owner);
            }
        }
    }

    /// Drops the ended entries in `key`'s order. Once the longest life of an entry has passed since the last sweep of
    /// each key's order, it sweeps each key's order instead, so the entries of a key that reads no more leave too,
    /// since an entry that stood at the last such sweep has ended by this one. That walk of the whole map runs at most
    /// once in an entry's longest life.
    fn sweep(&mut self, key: &KeyId, now: i64) {
        let Tokens {
            entries,
            orders,
            swept_at,
            ..
        } = self;
        if now.saturating_sub(*swept_at) >= LIFE_MAX_MS {
            *swept_at = now;
            orders.retain(|_, order| {
                drop_ended(entries, order, now);
                !order.is_empty()
            });
            return;
        }
        let Some(order) = orders.get_mut(key) else {
            return;
        };
        drop_ended(entries, order, now);
        if order.is_empty() {
            orders.remove(key);
        }
    }
}

/// Drops the ended entries of `order` from it and from `entries`.
fn drop_ended(entries: &mut HashMap<TokenHash, Stored>, order: &mut VecDeque<TokenHash>, now: i64) {
    order.retain(|hash| {
        let live = entries.get(hash).is_some_and(|stored| stored.ends_at > now);
        if !live {
            entries.remove(hash);
        }
        live
    });
}

/// The tokens the keyed page reads and grants handed out, by the SHA-256 of each, in memory alone.
#[derive(Default)]
pub(crate) struct TokenMap(Mutex<Tokens>);

impl TokenMap {
    fn tokens(&self) -> MutexGuard<'_, Tokens> {
        self.0.lock().expect("token map poisoned")
    }

    /// Stores a page read's token of the client's shape until the end that its part 5 names, under the rules of
    /// `insert`.
    pub(crate) fn store(&self, token: &str, admitted: Admitted, key: &str, path: &str, now: i64) {
        if token_shaped(token) {
            self.insert(token, end_of(token, now), admitted, key, path, now);
        }
    }

    /// Stores an upload token of a grant until `ends_at`, the grant's `expiresAt` in milliseconds, held between
    /// `LIFE_MIN_MS` and `LIFE_MAX_MS` behind `now`. `None` takes the longest life.
    pub(crate) fn store_upload(
        &self,
        token: &str,
        ends_at: Option<i64>,
        admitted: Admitted,
        key: &str,
        path: &str,
        now: i64,
    ) {
        if (1..=TOKEN_MAX).contains(&token.len()) {
            self.insert(token, held_end(ends_at, now), admitted, key, path, now);
        }
    }

    /// Stores the read's entry until `ends_at` under a stamp no earlier entry of the map carries. A token that stands
    /// under another key turns to `Readers::Two` in place, under a new stamp, with one DEBUG line. `key` is the label
    /// of the read's key and `path` the read's path without its query, both for that line.
    fn insert(
        &self,
        token: &str,
        ends_at: i64,
        admitted: Admitted,
        key: &str,
        path: &str,
        now: i64,
    ) {
        let hash = TokenHash::of(token);
        let reader = key_of(&admitted);
        let mut guard = self.tokens();
        let tokens = &mut *guard;
        tokens.sweep(&reader, now);
        if tokens
            .entries
            .get(&hash)
            .is_some_and(|stored| stored.ends_at <= now)
        {
            tokens.remove(hash);
        }
        let stamp = tokens.stamp();
        if let Some(stored) = tokens.entries.get_mut(&hash) {
            let Readers::One {
                admitted: held,
                key: first,
            } = &stored.readers
            else {
                return;
            };
            if key_of(held) == reader {
                stored.readers = Readers::One {
                    admitted,
                    key: key.to_owned(),
                };
                stored.ends_at = ends_at;
                stored.stamp = stamp;
                if let Some(order) = tokens.orders.get_mut(&reader) {
                    order.retain(|held| *held != hash);
                    order.push_back(hash);
                }
            } else {
                tracing::debug!(
                    path,
                    first_key = %first,
                    second_key = %key,
                    "a token that two keys read admits nothing"
                );
                // The end and the place in the first key's order stay, so the entry leaves as that key's would.
                stored.readers = Readers::Two;
                stored.stamp = stamp;
            }
            return;
        }
        tokens.entries.insert(
            hash,
            Stored {
                ends_at,
                owner: reader.clone(),
                readers: Readers::One {
                    admitted,
                    key: key.to_owned(),
                },
                stamp,
            },
        );
        let order = tokens.orders.entry(reader).or_default();
        order.push_back(hash);
        let oldest = (order.len() > KEY_BOUND)
            .then(|| order.pop_front())
            .flatten();
        if let Some(oldest) = oldest {
            tokens.entries.remove(&oldest);
        }
    }

    /// The entry of a socket request's token: `None` where the list holds no entry of the token's shape or more than
    /// one, and under the rules of `lookup`.
    pub(crate) fn entry(&self, headers: &HeaderMap, now: i64) -> Option<Entry> {
        self.lookup(offered(headers)?, now)
    }

    /// The entry of the request's one `x-upload-token` line, under the rules of `lookup`. A token of a page token's
    /// shape finds none, so the token of a page read admits no upload. A grant's upload token holds no dot, so none
    /// has that shape.
    pub(crate) fn upload_entry(&self, headers: &HeaderMap, now: i64) -> Option<Entry> {
        self.lookup(
            upload_token(headers).filter(|token| !token_shaped(token))?,
            now,
        )
    }

    /// The entry of `token`: `None` where no entry stands for it, where it has ended, or where two keys read it.
    fn lookup(&self, token: &str, now: i64) -> Option<Entry> {
        let hash = TokenHash::of(token);
        let mut tokens = self.tokens();
        let stored = tokens.entries.get(&hash)?;
        if stored.ends_at <= now {
            tokens.remove(hash);
            return None;
        }
        match &stored.readers {
            Readers::One { admitted, .. } => Some(Entry {
                admitted: admitted.clone(),
                hash,
                stamp: stored.stamp,
            }),
            Readers::Two => None,
        }
    }

    /// Removes the entry this lookup read. An entry stored or turned since stands.
    pub(crate) fn forget(&self, entry: &Entry) {
        let mut tokens = self.tokens();
        if tokens
            .entries
            .get(&entry.hash)
            .is_some_and(|stored| stored.stamp == entry.stamp)
        {
            tokens.remove(entry.hash);
        }
    }
}

/// The request's one token: the one entry of the token's shape in its `Sec-WebSocket-Protocol` lines, read as one comma
/// list. The router forwards the caller's lines as sent, so a list that holds a second token, or a line it cannot
/// read, admits nothing it did not check.
fn offered(headers: &HeaderMap) -> Option<&str> {
    let mut found = None;
    for line in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        for item in line.to_str().ok()?.split(',').map(str::trim) {
            if token_shaped(item) {
                if found.is_some() {
                    return None;
                }
                found = Some(item);
            }
        }
    }
    found
}

/// The request's one `x-upload-token` line. The router forwards each line as sent, so a second line admits nothing it
/// did not check.
fn upload_token(headers: &HeaderMap) -> Option<&str> {
    one_line(headers, "x-upload-token")
}

/// The client's shape of a token: six dot-joined parts over `[A-Za-z0-9_-]`, at most 1,024 characters.
fn token_shaped(value: &str) -> bool {
    (1..=TOKEN_MAX).contains(&value.len())
        && value.split('.').count() == 6
        && value.split('.').all(url_safe)
}

/// A page token's end, on the relay's clock: the token's part 5 as Unix seconds, under the rules of `held_end`.
fn end_of(token: &str, now: i64) -> i64 {
    let named = token
        .split('.')
        .nth(4)
        .and_then(|part| part.parse::<i64>().ok())
        .map(|seconds| seconds.saturating_mul(1_000));
    held_end(named, now)
}

/// An entry's end, on the relay's clock: the end that the answer named, in milliseconds, held between 300 s and 900 s
/// behind the read, and 900 s where the answer named none.
fn held_end(named: Option<i64>, now: i64) -> i64 {
    named.map_or(now + LIFE_MAX_MS, |end| {
        end.clamp(now + LIFE_MIN_MS, now + LIFE_MAX_MS)
    })
}

/// Which answer a tee reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    /// A grant of uploads: each `X-Upload-Token` with the `expiresAt` ahead of it, stored at the piece that completes
    /// the token.
    Grant,
    /// A page read: its first `syncToken`, stored at the body's clean end.
    Page,
}

impl Read {
    /// The names of the members that the scan of such an answer hands on.
    fn names(self) -> &'static [&'static [u8]] {
        match self {
            Read::Grant => &[EXPIRES_AT, UPLOAD_TOKEN],
            Read::Page => &[SYNC_TOKEN],
        }
    }
}

/// The decoded bytes of an answer, searched for the members with a string value whose names `read` lists. It hands
/// each one on in the order of the bytes, and a page's scan ends at its first. It keeps the last `WINDOW` bytes across
/// its writes, so a member that straddles two of them is found.
struct Scan {
    /// The members found and not yet taken: the name with its quotes, and the value, a page's a candidate until the
    /// body ended clean.
    hits: Vec<(&'static [u8], String)>,
    read: Read,
    /// The place in `window` the next search starts at. A place ahead of it holds no name, another member or a member
    /// handed on, and another member stays one whatever bytes come behind it.
    searched: usize,
    window: Vec<u8>,
}

impl Scan {
    fn new(read: Read) -> Scan {
        Scan {
            hits: Vec::new(),
            read,
            searched: 0,
            window: Vec::new(),
        }
    }

    /// Whether the scan found what it reads and looks no further.
    fn ended(&self) -> bool {
        self.read == Read::Page && !self.hits.is_empty()
    }
}

/// What the window holds of a member at one place.
enum Member {
    /// The value, or as much of it as can still be a token where it runs on past one.
    Value(String),
    /// The window ends ahead of the value's end.
    Pending,
    /// Another member, or the name as a value.
    Not,
}

impl Write for Scan {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.ended() {
            return Ok(data.len());
        }
        self.window.extend_from_slice(data);
        let names = self.read.names();
        // A name that the window's end cuts starts in its last bytes, fewer than the longest name holds.
        let cut = names.iter().map(|name| name.len() - 1).max().unwrap_or(0);
        let mut from = self.searched;
        let resume = loop {
            let next = self.window[from..]
                .iter()
                .enumerate()
                .filter(|&(_, &byte)| byte == b'"')
                .find_map(|(offset, _)| {
                    let at = from + offset;
                    names
                        .iter()
                        .find(|name| self.window[at..].starts_with(name))
                        .map(|name| (at, *name))
                });
            let Some((at, name)) = next else {
                break from.max(self.window.len().saturating_sub(cut));
            };
            match member_at(&self.window[at + name.len()..]) {
                Member::Value(value) => {
                    self.hits.push((name, value));
                    if self.ended() {
                        self.window = Vec::new();
                        return Ok(data.len());
                    }
                    from = at + 1;
                }
                Member::Pending => break at,
                Member::Not => from = at + 1,
            }
        };
        let behind = self.window.len().saturating_sub(WINDOW);
        self.window.drain(..behind);
        self.searched = resume.saturating_sub(behind);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The member whose name ends right ahead of `rest`: whitespace, a colon, whitespace and a string's opening quote,
/// then the value up to its closing quote.
fn member_at(rest: &[u8]) -> Member {
    let mut bytes = rest.iter().copied().enumerate();
    let mut next = || bytes.find(|(_, byte)| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r'));
    match next() {
        Some((_, b':')) => {}
        Some(_) => return Member::Not,
        None => return Member::Pending,
    }
    let start = match next() {
        Some((at, b'"')) => at + 1,
        Some(_) => return Member::Not,
        None => return Member::Pending,
    };
    let value = &rest[start..];
    match value.iter().position(|byte| *byte == b'"') {
        Some(end) => Member::Value(String::from_utf8_lossy(&value[..end]).into_owned()),
        // No token runs this long, so the value is no token whatever follows.
        None if value.len() > TOKEN_MAX => {
            Member::Value(String::from_utf8_lossy(&value[..=TOKEN_MAX]).into_owned())
        }
        None => Member::Pending,
    }
}

/// The tee of one answer that hands out tokens, a page read's or a grant's, `None` for a call that hands out none.
pub(crate) struct Tee {
    admitted: Admitted,
    /// `None` once a decode failed, which ends the tee with nothing more stored.
    decoder: Option<SinkDecoder<Scan>>,
    key: String,
    map: Arc<TokenMap>,
    now: i64,
    path: String,
    /// The end that a grant's last `expiresAt` named and that no token took yet.
    pending_end: Option<i64>,
}

impl Tee {
    /// The tee of a keyed `GET` of `/api/frame/` and one segment other than a socket row's path, or of a keyed `POST`
    /// of `/api/artifacts/mcp` whose lines `mcp-method: tools/call` and `mcp-name: authorize_upload` name the grant's
    /// call, that the upstream answered `200`, whatever its query. Another tool's result can hold members that other
    /// people wrote, so no other call's answer is read, and the server refuses a call whose two lines differ from its
    /// body. `headers` is the call's head, `key` the label of the call's key and `path` the call's path without its
    /// query.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn of(
        map: &Arc<TokenMap>,
        sockets: &[SocketRow],
        method: &str,
        path: &str,
        headers: &HeaderMap,
        head: &ResponseHead,
        admitted: &Admitted,
        key: &str,
        now: i64,
    ) -> Option<Tee> {
        if head.status != 200 {
            return None;
        }
        let plain = plain_path(path)?;
        let page = || {
            plain
                .strip_prefix(b"/api/frame/")
                .is_some_and(|slug| !slug.is_empty() && !slug.contains(&b'/'))
                && !sockets
                    .iter()
                    .any(|row| row.path.as_bytes() == plain.as_slice())
        };
        let read = match method {
            "GET" if page() => Read::Page,
            "POST"
                if plain == ARTIFACTS_MCP.as_bytes()
                    && one_line(headers, "mcp-method") == Some("tools/call")
                    && one_line(headers, "mcp-name") == Some("authorize_upload") =>
            {
                Read::Grant
            }
            _ => return None,
        };
        let Ok(coding) = encoding(head) else {
            unscanned("unknown_coding", path);
            return None;
        };
        Some(Tee {
            admitted: admitted.clone(),
            decoder: Some(decoder_into(coding, Scan::new(read))),
            key: key.to_owned(),
            map: Arc::clone(map),
            now,
            path: path.to_owned(),
            pending_end: None,
        })
    }

    /// One piece of the body, ahead of its hand-over to the caller. A grant's tee stores each token that the piece
    /// completed, so its entry stands before the caller can read the token's last byte. A page's tee stores nothing
    /// here.
    pub(crate) fn feed(&mut self, piece: &[u8]) {
        let Some(decoder) = &mut self.decoder else {
            return;
        };
        if decoder.sink().ended() {
            return;
        }
        if decoder.feed(piece).is_err() {
            unscanned("undecodable", &self.path);
            self.decoder = None;
            return;
        }
        if decoder.sink().read == Read::Grant {
            let hits = std::mem::take(&mut decoder.sink().hits);
            self.grant(hits);
        }
    }

    /// The body's clean end: scans what the decoder kept back, and stores a page's token or each token of a grant
    /// that this scan brought. A tee that is dropped without this call stores nothing more.
    pub(crate) fn end(mut self) {
        let Some(mut decoder) = self.decoder.take() else {
            return;
        };
        let read = decoder.sink().read;
        let hits = if decoder.sink().ended() {
            std::mem::take(&mut decoder.sink().hits)
        } else {
            match decoder.finish() {
                Ok(scan) => scan.hits,
                Err(_) => {
                    unscanned("undecodable", &self.path);
                    return;
                }
            }
        };
        match read {
            Read::Grant => self.grant(hits),
            Read::Page => {
                if let Some((_, token)) = hits.into_iter().next() {
                    self.map
                        .store(&token, self.admitted, &self.key, &self.path, self.now);
                }
            }
        }
    }

    /// Stores each upload token of a grant's `hits` with the end of the `expiresAt` that stood ahead of it.
    fn grant(&mut self, hits: Vec<(&'static [u8], String)>) {
        for (name, value) in hits {
            if name == EXPIRES_AT {
                self.pending_end = rfc3339_millis(&value);
            } else {
                self.map.store_upload(
                    &value,
                    self.pending_end.take(),
                    self.admitted.clone(),
                    &self.key,
                    &self.path,
                    self.now,
                );
            }
        }
    }
}

/// The tee's one line where it ends with nothing more scanned: the cause and the path, and no byte of the body.
fn unscanned(cause: &'static str, path: &str) {
    tracing::debug!(
        cause,
        path,
        "an answer that hands out tokens was not scanned"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use phoebis_store::Feature;

    fn admitted() -> Admitted {
        Admitted {
            account_id: "a".into(),
            feature: Feature::Artifacts,
            key_generation: 1,
            key_id: "desktop".into(),
            sign_in: (1, 1),
        }
    }

    #[test]
    fn a_removal_spares_an_entry_stored_since() {
        let token = "aaa.bbb.owner_agent.1000.1600.sig";
        let mut headers = HeaderMap::new();
        headers.insert(
            "sec-websocket-protocol",
            format!("frame-sync.v1,{token}").parse().unwrap(),
        );
        let map = TokenMap::default();
        map.store(token, admitted(), "desktop", "/api/frame/x", 1_000_000);
        let first = map.entry(&headers, 1_000_000).unwrap();
        map.forget(&first);
        map.store(token, admitted(), "desktop", "/api/frame/x", 1_000_000);
        map.forget(&first);
        assert!(map.entry(&headers, 1_000_000).is_some());
    }

    #[test]
    fn a_name_cut_at_the_end_of_a_write_past_the_window_is_found_by_the_next() {
        let mut first = vec![b'x'; 2_000];
        first.extend_from_slice(b"\"syncToken");
        let mut scan = Scan::new(Read::Page);
        scan.write_all(&first).unwrap();
        scan.write_all(b"\": \"aaa.bbb.owner_agent.1000.1600.sig\"")
            .unwrap();
        assert_eq!(
            scan.hits,
            [(SYNC_TOKEN, "aaa.bbb.owner_agent.1000.1600.sig".to_owned())]
        );
    }
}
