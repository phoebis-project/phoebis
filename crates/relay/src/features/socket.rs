//! A socket through the feature listener: the shape of a socket request, the identity a socket was admitted with and
//! the checks that read it, the send of the upgrade request, the `101` that goes back, and the tunnel of bytes the
//! connection's own task carries behind it. Nothing here names how a feature admits its sockets.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderName, Uri, Version};
use axum::response::Response;
use bytes::BytesMut;
use hyper::upgrade::OnUpgrade;
use phoebis_bus::FeatureOutcome;
use phoebis_profile::{FeatureTable, Plane, SocketRow};
use phoebis_routing::{feature_ready, Obstacle, RegistrySnapshot};
use phoebis_store::{AccountRow, ApiKeyRow, Feature};
use phoebis_transport::control::{ControlAnswer, UpgradeAnswer};
use phoebis_transport::pool::Conn;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior};

use super::forward::{answered, bodiless, case_of, detail_of, Call, Ending};
use super::{no_body, plain_path, Listener};
use crate::errors::UPSTREAM_UNREACHABLE;
use crate::headers::Hop;
use crate::messages::{built, copied_head, with_line, Relay};
use crate::serve::{stopped, Accepted, RecordedIo};

/// The most one read of either leg hands over: the payload of one TLS record.
const COPY_BUFFER: usize = 16 * 1024;

/// The identity a socket or an upload was admitted with. The admission and each later check read it against one
/// snapshot.
#[derive(Clone, Debug)]
pub(crate) struct Admitted {
    pub(crate) account_id: String,
    pub(crate) feature: Feature,
    pub(crate) key_generation: i64,
    pub(crate) key_id: String,
    /// The account's sign-in, as `AccountRow::sign_in` answers it and as `AccessToken::sign_in` holds it.
    pub(crate) sign_in: (u64, u64),
}

/// The check an identity failed.
pub(crate) enum Unheld {
    /// `feature_ready` refuses the account, with the key's label for the refusal.
    Account(String, Obstacle),
    Key,
    Selection,
    SignIn,
}

impl Unheld {
    /// The failed check's word in the tunnel's line: `account`, `key`, `selection` or `sign_in`.
    pub(crate) fn word(&self) -> &'static str {
        match self {
            Unheld::Account(..) => "account",
            Unheld::Key => "key",
            Unheld::Selection => "selection",
            Unheld::SignIn => "sign_in",
        }
    }
}

/// The checks in their order: the key, the selection, the sign-in pair, `feature_ready`.
pub(crate) fn held<'a>(
    snapshot: &'a RegistrySnapshot,
    admitted: &Admitted,
    now: i64,
) -> Result<(&'a ApiKeyRow, &'a AccountRow), Unheld> {
    let key = snapshot
        .authenticate_id(&admitted.key_id, admitted.key_generation, now)
        .map_err(|_| Unheld::Key)?;
    if snapshot.feature_account(key, admitted.feature) != Some(admitted.account_id.as_str()) {
        return Err(Unheld::Selection);
    }
    if !signed_in_as(snapshot, &admitted.account_id, admitted.sign_in) {
        return Err(Unheld::SignIn);
    }
    let account = feature_ready(snapshot, &admitted.account_id, now)
        .map_err(|obstacle| Unheld::Account(key.label.clone(), obstacle))?;
    Ok((key, account))
}

/// Whether the snapshot's account under `account_id` stands in `sign_in`, its incarnation and its lifecycle generation.
pub(crate) fn signed_in_as(
    snapshot: &RegistrySnapshot,
    account_id: &str,
    sign_in: (u64, u64),
) -> bool {
    snapshot
        .account(account_id)
        .is_some_and(|row| row.sign_in() == sign_in)
}

/// The socket row a request falls under: an HTTP/1.1 `GET` whose host and plain path equal a row's, whose head asks
/// for a WebSocket and declares no body. The server upgrades no request of an earlier version, so such a request meets
/// the key check as each other request does.
pub(crate) fn row_of(
    table: &'static FeatureTable,
    method: &str,
    version: Version,
    host: Option<&str>,
    uri: &Uri,
    headers: &HeaderMap,
) -> Option<&'static SocketRow> {
    if method != "GET" || version < Version::HTTP_11 {
        return None;
    }
    let host = host?;
    let websocket = lists(headers, header::UPGRADE, |protocol| {
        // A protocol names its version behind a slash, which the shape does not read.
        let name = protocol.split('/').next().unwrap_or(protocol);
        name.eq_ignore_ascii_case("websocket")
    });
    let upgrade = lists(headers, header::CONNECTION, |option| {
        option.eq_ignore_ascii_case("upgrade")
    });
    if !(websocket && upgrade && no_body(headers)) {
        return None;
    }
    let path = plain_path(uri.path())?;
    table
        .sockets
        .iter()
        .find(|row| row.host == host && row.path.as_bytes() == path.as_slice())
}

/// Whether one item of the comma lists of `name`'s lines holds for `item`.
fn lists(headers: &HeaderMap, name: HeaderName, item: impl Fn(&str) -> bool) -> bool {
    headers.get_all(name).iter().any(|line| {
        line.to_str()
            .is_ok_and(|line| line.split(',').map(str::trim).any(&item))
    })
}

/// The open sockets, by key and in total.
#[derive(Default)]
pub(crate) struct Sockets(Mutex<Counts>);

#[derive(Default)]
struct Counts {
    keys: HashMap<String, usize>,
    total: usize,
}

/// The count that had no place.
pub(crate) enum Full {
    Key,
    Total,
}

impl Sockets {
    /// A place in both counts, without a wait. The key's count is read first. The place keeps a clone of the handle.
    pub(crate) fn try_take(
        self: &Arc<Sockets>,
        key_id: &str,
        key_bound: usize,
        total_bound: usize,
    ) -> Result<SocketPlace, Full> {
        let mut counts = self.0.lock().expect("socket counts poisoned");
        let held = counts.keys.get(key_id).copied().unwrap_or(0);
        if held >= key_bound {
            return Err(Full::Key);
        }
        if counts.total >= total_bound {
            return Err(Full::Total);
        }
        counts.keys.insert(key_id.to_owned(), held + 1);
        counts.total += 1;
        Ok(SocketPlace {
            key_id: key_id.to_owned(),
            sockets: Arc::clone(self),
        })
    }
}

/// One socket's place in both counts, freed on drop.
pub(crate) struct SocketPlace {
    key_id: String,
    sockets: Arc<Sockets>,
}

impl Drop for SocketPlace {
    fn drop(&mut self) {
        let mut counts = self.sockets.0.lock().expect("socket counts poisoned");
        counts.total -= 1;
        if let Some(held) = counts.keys.get_mut(&self.key_id) {
            *held -= 1;
            if *held == 0 {
                counts.keys.remove(&self.key_id);
            }
        }
    }
}

/// The send of an admitted socket request and its answer. Ahead of the answer to a `101` the identity is checked once
/// more, through `held` on a snapshot of that moment. A failed check drops the upstream connection, withdraws the
/// call's end and hands the call back with the check, for the refusal its caller answers. `place` goes into the tunnel
/// at a `101` that passed its check and frees at the return on each other road, ahead of the answer.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn open(
    listener: &Listener,
    row: &'static SocketRow,
    admitted: Admitted,
    key: &ApiKeyRow,
    account: &AccountRow,
    mut parts: Parts,
    call: Call,
    place: SocketPlace,
) -> Result<Response, (Call, Unheld)> {
    let Listener { control, relay, .. } = listener;
    let mut ending = Ending::sent(
        relay,
        call.clone(),
        account.id.clone(),
        row.feature,
        key.id.clone(),
    );
    let slot = parts.extensions.get::<Handover>().cloned();
    let (Some(slot), Some(client)) = (slot, parts.extensions.remove::<OnUpgrade>()) else {
        // Each connection of the feature listener carries both, so this names a request that reached the handler
        // some other way, and nothing goes upstream for it.
        let answer = unreachable(&call, &key.label, "unupgradable", None);
        ending.unanswered();
        return Ok(answer);
    };
    let request = bodiless("GET", &parts, row.host, Hop::Socket);
    ending.arm();
    let (connect, head) = (relay.limits.connect_timeout, relay.limits.head_timeout);
    // A fresh connection on either plane, which no pool takes back: the socket's protocol owns it from the `101`.
    let sent = match row.plane {
        Plane::Inference => {
            relay
                .pool
                .send_upgrade(request, row.host, connect, head)
                .await
        }
        Plane::Control => control.send_upgrade(request, row.host, connect, head).await,
    };
    match sent {
        Ok(UpgradeAnswer::Switched {
            conn,
            head,
            leftover,
        }) => {
            // The send can wait out the head bound, and a key deleted meanwhile opens no socket. The refusal is then
            // the call's one end, so the call that got no `101` leaves no row, and the return drops the connection.
            if let Err(unheld) = held(&relay.router().snapshot(), &admitted, (relay.clock)()) {
                ending.withdraw();
                return Err((call, unheld));
            }
            // The record is the upgrade request's, so it ends at the `101` the caller gets, whatever the socket's life.
            ending.went_back(head.status);
            ending.end(FeatureOutcome::Forwarded);
            slot.leave(Tunnel {
                admitted,
                client,
                key: key.label.clone(),
                leftover,
                method: call.method,
                opened: Instant::now(),
                path: call.path,
                place,
                relay: Arc::clone(relay),
                upstream: conn,
            });
            Ok(switched(&head))
        }
        Ok(UpgradeAnswer::Answered(ControlAnswer { head, body })) => {
            Ok(answered(head, body, None, None, ending, None))
        }
        Err(failure) => {
            ending.unanswered();
            let detail = detail_of(&failure);
            Ok(unreachable(
                &call,
                &key.label,
                case_of(&failure),
                detail.as_deref(),
            ))
        }
    }
}

/// The `502` of a feature call that failed ahead of the upstream's answer, behind its line at WARN, which the default
/// log takes: each such call has a key's label, so no caller without a key or a key's token can write it.
pub(super) fn unreachable(
    call: &Call,
    key: &str,
    case: &'static str,
    detail: Option<&str>,
) -> Response {
    tracing::warn!(
        outcome = "failed",
        method = %call.method,
        path = call.path.as_str(),
        key = %key,
        case,
        detail,
        "a feature call failed ahead of the upstream's answer"
    );
    UPSTREAM_UNREACHABLE.response(&call.id)
}

/// The slot of one connection: an admitted socket's handler leaves the tunnel there, and the connection's future
/// takes it once hyper has handed the stream over.
#[derive(Clone, Default)]
pub(crate) struct Handover(Arc<Mutex<Option<Tunnel>>>);

impl Handover {
    pub(crate) fn take(&self) -> Option<Tunnel> {
        self.0.lock().expect("handover slot poisoned").take()
    }

    fn leave(&self, tunnel: Tunnel) {
        *self.0.lock().expect("handover slot poisoned") = Some(tunnel);
    }
}

/// The client's `OnUpgrade`, the upstream connection with the bytes that came behind its `101`, the identity the socket
/// was admitted with and the relay whose registry its checks read, the socket's place in the counts, and what the
/// tunnel's line names.
pub(crate) struct Tunnel {
    admitted: Admitted,
    client: OnUpgrade,
    key: String,
    leftover: BytesMut,
    method: String,
    opened: Instant,
    path: String,
    place: SocketPlace,
    relay: Arc<Relay>,
    upstream: Conn,
}

impl Tunnel {
    /// Runs to the tunnel's end and writes its line. A `stop` that is set, or flips, ends it at once, and so do a check
    /// that the admitted identity fails and the idle time with no byte in either direction. The client's stream is the
    /// accepted one, taken out of hyper's `Upgraded` and out of the head recorder, and the bytes hyper read past the
    /// request's head go to the upstream ahead of the first copy.
    pub(crate) async fn run(self, mut stop: watch::Receiver<bool>) {
        let Tunnel {
            admitted,
            client,
            key,
            leftover,
            method,
            opened,
            path,
            place,
            relay,
            upstream,
        } = self;
        let started = Instant::now();
        // The instant of the last byte in either direction. Its first value is the run's start, so the idle bound holds
        // over the hand-over and the first writes too.
        let last = Mutex::new(started);
        let idle = relay.limits.socket_idle_timeout;
        // A socket need not end by itself, and its client can die without a close where no keepalive finds it. So the
        // stop ends it at once, since a tunnel that waited out the drain would hold each stop for its bound, a check
        // ends one whose admission no longer holds, the idle time ends one whose two sides went silent, and the bound
        // on the client's unacknowledged bytes ends one whose client died while the upstream still sends. A check
        // that fails wins over a byte or the idle time of the same poll, so a socket whose admission no longer holds
        // carries no more bytes and ends under the check's cause.
        let (cause, check) = tokio::select! {
            biased;
            () = stopped(&mut stop) => ("stopped", None),
            word = unheld(&relay, &admitted, opened) => ("check_failed", Some(word)),
            () = silent(&last, idle) => ("idle", None),
            cause = carry(client, upstream, leftover, place, &last, idle) => (cause, None),
        };
        tracing::debug!(
            cause,
            check,
            method = %method,
            path = path.as_str(),
            key = %key,
            life_ms = u64::try_from(opened.elapsed().as_millis()).unwrap_or(u64::MAX),
            "a socket's tunnel ended"
        );
    }
}

/// The words of one leg's end in the tunnel's line.
struct Leg {
    ended: &'static str,
    failed: &'static str,
}

const CLIENT: Leg = Leg {
    ended: "client_ended",
    failed: "client_failed",
};

const UPSTREAM: Leg = Leg {
    ended: "upstream_ended",
    failed: "upstream_failed",
};

/// A socket's place and its two legs, each in its halves, from the moment the client's stream is in hand. The place is
/// the first field, since a struct's fields drop in the order of their declaration, so it frees ahead of the legs on
/// each road out, the return of `carry` and the drop of its future alike: a client that reads its connection's end can
/// dial again at once, and its request must find the place its own tunnel held free.
struct Legs {
    _place: SocketPlace,
    client_read: ReadHalf<Accepted>,
    client_write: WriteHalf<Accepted>,
    upstream_read: ReadHalf<Conn>,
    upstream_write: WriteHalf<Conn>,
}

/// The two legs of a tunnel to the first end of a direction, with its cause. The place and both legs free on the
/// return, and on the drop of this future at the tunnel's other ends, the stop, a failed check and the idle time. No
/// close frame is written on either road, so the session reads a lost connection and dials again. Each copy writes
/// the instant of its last byte into `last`, and the client's connection takes `idle` as its bound on unacknowledged
/// bytes.
async fn carry(
    client: OnUpgrade,
    upstream: Conn,
    leftover: BytesMut,
    place: SocketPlace,
    last: &Mutex<Instant>,
    idle: Duration,
) -> &'static str {
    let Ok(upgraded) = client.await else {
        return CLIENT.failed;
    };
    // Each connection of the feature listener hands over this type.
    let Ok(parts) = upgraded.downcast::<RecordedIo>() else {
        return CLIENT.failed;
    };
    // Out of the recorder too: its parse would meet each byte of the socket's life, and nothing reads its queue
    // behind the upgrade.
    let accepted = parts.io.into_inner().into_inner();
    bound_unacknowledged(&accepted, idle);
    let (client_read, client_write) = tokio::io::split(accepted);
    let (upstream_read, upstream_write) = tokio::io::split(upstream);
    let mut legs = Legs {
        _place: place,
        client_read,
        client_write,
        upstream_read,
        upstream_write,
    };
    if whole(&mut legs.client_write, &leftover).await.is_err() {
        return CLIENT.failed;
    }
    if whole(&mut legs.upstream_write, &parts.read_buf)
        .await
        .is_err()
    {
        return UPSTREAM.failed;
    }
    // A direction that ends ends both, so a client that left with no close frame frees the upstream connection at
    // once, and no loop shuts the other leg's half down at its own read's end.
    tokio::select! {
        cause = pass(&mut legs.client_read, &mut legs.upstream_write, CLIENT, UPSTREAM, last) => cause,
        cause = pass(&mut legs.upstream_read, &mut legs.client_write, UPSTREAM, CLIENT, last) => cause,
    }
}

/// Bounds at `idle` how long bytes sent to a socket's client may stay unacknowledged, or wait unsent behind a client
/// that takes none. The idle time cannot end a socket whose client died without a close while the upstream still
/// sends: each byte of the upstream starts that time again, and the write toward the client lands in the kernel's
/// buffer. Under this bound the kernel ends the connection, and the tunnel's next read or write on the client's leg
/// fails. A set that fails leaves the socket under the idle time alone.
#[cfg(target_os = "linux")]
fn bound_unacknowledged(client: &Accepted, idle: Duration) {
    use tokio_util::either::Either;

    let stream = match client {
        Either::Left(plain) => plain,
        Either::Right(tls) => tls.get_ref(),
    };
    let _ = socket2::SockRef::from(stream).set_tcp_user_timeout(Some(idle));
}

/// The bound is the Linux kernel's.
#[cfg(not(target_os = "linux"))]
fn bound_unacknowledged(_client: &Accepted, _idle: Duration) {}

/// One direction's copy, to the end or the failure of its read, or the failure of its write. Each read that brings
/// bytes writes its instant into `last`.
async fn pass(
    from: &mut (impl AsyncRead + Unpin),
    to: &mut (impl AsyncWrite + Unpin),
    reader: Leg,
    writer: Leg,
    last: &Mutex<Instant>,
) -> &'static str {
    let mut buffer = vec![0; COPY_BUFFER];
    loop {
        let read = match from.read(&mut buffer).await {
            Ok(0) => return reader.ended,
            Ok(read) => read,
            Err(_) => return reader.failed,
        };
        *last.lock().expect("last byte's instant poisoned") = Instant::now();
        if whole(to, &buffer[..read]).await.is_err() {
            return writer.failed;
        }
    }
}

/// Resolves with the word of the first check that `admitted` fails. Each check reads the registry's snapshot anew. The
/// first falls one interval behind `checked`, the instant of the check at the upstream's `101`, at which the identity
/// held, and each later one an interval behind the last, so a check that runs late moves the later ones with it and
/// none is caught up.
async fn unheld(relay: &Relay, admitted: &Admitted, checked: Instant) -> &'static str {
    let every = relay.limits.socket_check_interval;
    let mut checks = tokio::time::interval_at(checked + every, every);
    checks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        checks.tick().await;
        // The snapshot drops here, ahead of the next wait, so an open socket holds no registry of an earlier moment.
        let failed = held(&relay.router().snapshot(), admitted, (relay.clock)())
            .err()
            .map(|unheld| unheld.word());
        if let Some(word) = failed {
            return word;
        }
    }
}

/// Resolves once `idle` has passed since the instant `last` holds. It sleeps to that instant plus `idle` and reads the
/// instant again when it wakes, so a byte that moved meanwhile starts the time again.
async fn silent(last: &Mutex<Instant>, idle: Duration) {
    let read = || *last.lock().expect("last byte's instant poisoned");
    let mut since = read();
    loop {
        tokio::time::sleep_until(since + idle).await;
        let latest = read();
        if latest == since {
            return;
        }
        since = latest;
    }
}

/// `bytes` written whole and flushed.
async fn whole(to: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> std::io::Result<()> {
    to.write_all(bytes).await?;
    to.flush().await
}

/// The `101` as the client gets it: the upstream's head as `copied_head` passes it, with the upstream's `connection`
/// and `upgrade` lines back in, since the client's handshake reads both.
fn switched(head: &phoebis_transport::response::ResponseHead) -> Response {
    let builder = head
        .headers
        .iter()
        .filter(|(name, _)| {
            name.eq_ignore_ascii_case("connection") || name.eq_ignore_ascii_case("upgrade")
        })
        .fold(copied_head(head, |_| false), |builder, (name, value)| {
            with_line(builder, name, value)
        });
    built(builder, Body::empty())
}
