//! The forward of a feature call the checks admitted: the body read whole under the model route's bounds, the head as
//! the caller sent it with the feature account's bearer in the caller's slot, and the answer handed back piece by piece
//! under the relay's filter. No answer reaches the account's routing state. The domain check leaves here too, with no
//! credential and under its one deadline, and so does an admitted upload, with no credential. Each call that went
//! upstream publishes its end through one guard, whichever plane carried it.

use std::io;

use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{header, HeaderMap};
use axum::response::Response;
use bytes::Bytes;
use phoebis_bus::{Bus, Event, FeatureCall, FeatureEnd, FeatureOutcome};
use phoebis_oauth::{AcquireError, Clock};
use phoebis_profile::{FeatureRow, Plane, UploadRow};
use phoebis_routing::{Obstacle, UNATTRIBUTED_POOL};
use phoebis_store::{AccountRow, ApiKeyRow, Secret};
use phoebis_transport::control::{ControlAnswer, ControlClient, StreamFailure};
use phoebis_transport::pool::{Conn, PoolKey};
use phoebis_transport::request::RawRequest;
use phoebis_transport::response::{framing, keep_alive, BodyReader, ResponseHead};
use phoebis_transport::TransportError;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::cap::Place;
use super::refresh_hold::Rejected;
use super::socket::{signed_in_as, Admitted};
use super::watch::Tee;
use super::Listener;
use crate::budget::Reservation;
use crate::casing::OriginalHead;
use crate::dispatch::{attempt, AttemptFailure, Sent};
use crate::errors::{
    feature_account_unavailable, key_body_reads, relay_failure, Failure, UPSTREAM_UNREACHABLE,
};
use crate::headers::{feature_headers, Hop};
use crate::messages::{
    built, copied_head, publish_from_drop, read_outcome, report_landed, target_of, Relay,
};
use crate::stream::Checkin;

/// Why a forward handed back no answer of the upstream's.
pub(crate) enum Unanswered {
    /// The manager refused the account's token for a state only the operator cures, or the account under the id no
    /// longer stands in the sign-in the call was admitted under.
    Refused(Failure),
    /// A failure ahead of the upstream's answer head, or at a pooled head whose length lines frame no body, by the word
    /// the WARN line names its case with, and the error's text, which the line takes as `detail`, since the word of a
    /// pooled connection's loss takes in a cut, a late head and an unreadable one. The text of a failed refresh can
    /// name the status and the error code of the token endpoint's answer, a code that the manager cuts to 64 printable
    /// bytes. No byte of the call's own answer goes on, so the text of `StreamFailure::Undecodable`, which can describe
    /// that answer's head, stays out.
    Failed(&'static str, Option<String>),
}

/// The body read whole under the model route's four bounds: the key's count of arriving bodies, the size, the
/// process's byte budget and the read's deadline. The reservation counts the body's bytes in the budget for as long as
/// the caller holds it. A head with neither `Content-Length` nor `Transfer-Encoding` frames no body, so it answers
/// `None` and takes no place in any of the bounds.
pub(crate) async fn read_body(
    relay: &Relay,
    key: &ApiKeyRow,
    headers: &HeaderMap,
    body: Body,
) -> Result<Option<(Bytes, Reservation)>, Failure> {
    let framed = [header::CONTENT_LENGTH, header::TRANSFER_ENCODING]
        .iter()
        .any(|name| headers.contains_key(name));
    if !framed {
        return Ok(None);
    }
    let Some(permit) = relay
        .body_reads
        .try_acquire(&key.id, relay.limits.key_body_reads)
    else {
        return Err(key_body_reads());
    };
    let mut reservation = relay.reserve_body(headers)?;
    let read = tokio::time::timeout(
        relay.limits.body_read_timeout,
        axum::body::to_bytes(body, relay.limits.max_request_bytes),
    )
    .await;
    drop(permit);
    let raw = read_outcome(read).map_err(|error| relay_failure(&error))?;
    // The declared length frames the body and the bound caps a chunked one, so this only shrinks.
    let shrunk = reservation.resize(raw.len() as u64);
    debug_assert!(shrunk.is_ok(), "the read outgrew its reservation");
    Ok(Some((raw, reservation)))
}

/// Sends the admitted call under `account`'s token on the row's plane and hands back the upstream's answer, its body
/// streaming as it arrives: on the control plane over a fresh connection, and on the inference plane over the
/// account's pooled connections toward the row's host. `body` is `None` for a head that framed none, which then leaves
/// with no length line, and a framed body, an empty one among them, keeps its line. A 401 that `wants_refresh` names
/// gets the account's one forced refresh and the call once more under the new token, and that answer goes back
/// whatever it is, while a refresh that gives no newer token sends the first 401 back as it came. A 401 under the
/// token the listener's holds keep for the account goes back as it came too, and a resend's own such 401 holds the new
/// token there. The call leaves under the sign-in it was admitted under alone: one that moved by the first send
/// refuses the call, and one that moved by its 401 sends that 401 back as it came. `ending` arms at the first send and
/// ends with the answer that goes back, or as unanswered where the forward fails ahead of a head or at a head whose
/// length lines frame no body. A page read's answer and a grant's pass the map of the listener's tokens on their way,
/// under the call's identity `admitted` and its key's label `key`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn forward(
    listener: &Listener,
    account: &AccountRow,
    row: &FeatureRow,
    method: &'static str,
    parts: &Parts,
    body: Option<Bytes>,
    mut ending: Ending,
    admitted: &Admitted,
    key: &str,
) -> Result<Response, Unanswered> {
    match answer_of(listener, account, row, method, parts, body, &mut ending).await {
        Ok(held) => {
            let tee = Tee::of(
                &listener.tokens,
                listener.table.sockets,
                method,
                parts.uri.path(),
                &parts.headers,
                held.head(),
                admitted,
                key,
                (listener.relay.clock)(),
            );
            held.streamed(ending, tee)
        }
        Err(unanswered) => {
            if let Unanswered::Failed(..) = unanswered {
                ending.unanswered();
            }
            Err(unanswered)
        }
    }
}

/// The answer that goes back to the caller, its body still on its connection.
async fn answer_of(
    listener: &Listener,
    account: &AccountRow,
    row: &FeatureRow,
    method: &'static str,
    parts: &Parts,
    body: Option<Bytes>,
    ending: &mut Ending,
) -> Result<Held, Unanswered> {
    let Listener {
        control,
        holds,
        relay,
        ..
    } = listener;
    let token = match relay.manager.acquire_for(account, None).await {
        Ok(token) => token,
        Err(error) => {
            report_landed(relay.router(), &error).await;
            return Err(match error {
                AcquireError::Disconnected
                | AcquireError::Quarantined
                | AcquireError::ReauthRequired(_)
                | AcquireError::Stale
                | AcquireError::Unpaired => {
                    Unanswered::Refused(feature_account_unavailable(&Obstacle::Unready))
                }
                AcquireError::NotRefreshed
                | AcquireError::ShuttingDown
                | AcquireError::Store(_)
                | AcquireError::Unavailable(_) => {
                    Unanswered::Failed("refresh_failed", Some(error.to_string()))
                }
            });
        }
    };
    if !signed_in(relay, account) {
        return Err(Unanswered::Refused(feature_account_unavailable(
            &Obstacle::Unready,
        )));
    }
    let request = |bearer: &Secret| {
        feature_request(
            method,
            parts,
            Some(bearer),
            row.host,
            Hop::from(row.plane),
            body.clone(),
        )
    };
    ending.arm();
    let first = send(
        relay,
        control,
        row.plane,
        account,
        row.host,
        request(&token.secret),
    )
    .await?;
    // A token the upstream rejected behind its own refresh gets no second one. The call went out once, since the
    // upstream can accept the token on another path, and its 401 goes back as it came. So does the 401 of a sign-in
    // that moved while the send waited. The refresh refuses a row of an earlier sign-in, and the snapshot names one
    // here with no store read.
    if !wants_refresh(first.head())
        || holds.holds(&account.id, Rejected::of(account, token.generation))
        || !signed_in(relay, account)
    {
        return Ok(first);
    }
    // The first answer stays unread while the refresh runs, so where no newer token comes it goes back as it came.
    match relay.manager.refresh_now(account, token.generation).await {
        Ok(fresh) => {
            // Dropped ahead of the resend, its connection with it, since a connection whose body went unread serves no
            // later call.
            drop(first);
            let second = send(
                relay,
                control,
                row.plane,
                account,
                row.host,
                request(&fresh.secret),
            )
            .await?;
            // A resend's 401 alone holds its token: a first 401 whose refresh gave no token and a resend the upstream
            // accepted each leave the next 401 its refresh.
            if wants_refresh(second.head()) {
                holds.set(&account.id, Rejected::of(account, fresh.generation));
            }
            Ok(second)
        }
        Err(error) => {
            report_landed(relay.router(), &error).await;
            Ok(first)
        }
    }
}

/// Sends an admitted upload once on the row's plane with no credential line and hands back the upstream's answer,
/// whatever its status. Arms `ending` right ahead of the send. No token is acquired, so no refresh and no resend
/// follow, and an upstream `401` goes back as it came.
pub(crate) async fn upload(
    listener: &Listener,
    account: &AccountRow,
    row: &UploadRow,
    parts: &Parts,
    body: Option<Bytes>,
    mut ending: Ending,
) -> Result<Response, Unanswered> {
    let Listener { control, relay, .. } = listener;
    let request = feature_request("PUT", parts, None, row.host, Hop::from(row.plane), body);
    ending.arm();
    let held = match send(relay, control, row.plane, account, row.host, request).await {
        Ok(held) => held,
        Err(unanswered) => {
            ending.unanswered();
            return Err(unanswered);
        }
    };
    held.streamed(ending, None)
}

/// Sends a call the listener serves without a key on the control plane, with no credential line, and outside the
/// refresh and the resend, since no account stands behind it: its 401 goes back as it came. `deadline` bounds the send
/// exactly, with the connect and the head bounds each capped at the time left, and then each read of the answer's body.
/// `ending` arms at the send and ends as `answered` says, or as unanswered where no head came. The error is the word
/// of the case in which no head came.
pub(crate) async fn keyless(
    listener: &Listener,
    host: &'static str,
    method: &'static str,
    parts: &Parts,
    deadline: Instant,
    mut ending: Ending,
) -> Result<Response, &'static str> {
    let Listener { control, relay, .. } = listener;
    let request = bodiless(method, parts, host, Hop::Close);
    let left = deadline.saturating_duration_since(Instant::now());
    let sent = control.send_streaming(
        request,
        host,
        relay.limits.connect_timeout.min(left),
        relay.limits.head_timeout.min(left),
    );
    ending.arm();
    let case = match tokio::time::timeout_at(deadline, sent).await {
        Ok(Ok(ControlAnswer { head, body })) => {
            return Ok(answered(head, body, None, Some(deadline), ending, None))
        }
        Ok(Err(failure)) => case_of(&failure),
        // No head came in the call's time: the connect and the head bounds are each capped at the time left, so
        // together they could run to about twice it, and this timer holds the call's one limit over both.
        Err(_) => "stalled",
    };
    ending.unanswered();
    Err(case)
}

/// The request of a shape that admits no body, toward `host` over `hop` with no credential line.
pub(super) fn bodiless(method: &'static str, parts: &Parts, host: &str, hop: Hop) -> RawRequest {
    // The shape admits an empty body alone, and a head that framed it by its length keeps that line, as a keyed
    // forward writes it.
    let body = parts
        .headers
        .contains_key(header::CONTENT_LENGTH)
        .then(Bytes::new);
    feature_request(method, parts, None, host, hop, body)
}

/// The request of a feature call toward `host` over `hop`: the caller's head with `bearer` in the caller's slot where
/// one is given, and `body`, whose length line it keeps. A `None` body leaves with no length line.
fn feature_request(
    method: &'static str,
    parts: &Parts,
    bearer: Option<&Secret>,
    host: &str,
    hop: Hop,
    body: Option<Bytes>,
) -> RawRequest {
    RawRequest {
        method,
        target: target_of(parts),
        headers: feature_headers(
            &parts.headers,
            parts.extensions.get::<OriginalHead>(),
            bearer,
            host,
            hop,
            body.as_ref().map(Bytes::len),
        ),
        body: body.unwrap_or_default(),
    }
}

/// Whether the account under `account`'s id still stands in the sign-in the call was admitted under, its incarnation
/// and its lifecycle generation, on the routing snapshot in force now. An acquisition reads a token by the id alone,
/// and each sign-in starts its tokens' count at 1. As on the model path, a write that landed and is not yet swapped
/// into the snapshot passes for the one reload it takes.
fn signed_in(relay: &Relay, account: &AccountRow) -> bool {
    signed_in_as(&relay.router().snapshot(), &account.id, account.sign_in())
}

/// Whether an answer asks for the account's credential once more: a 401 without `X-Mcp-Error-Code`. A connector that
/// wants its own sign-in names it in that line, and the client acts on that answer itself.
fn wants_refresh(head: &ResponseHead) -> bool {
    head.status == 401 && head.get("x-mcp-error-code").is_none()
}

/// An answer whose head arrived and whose body is still on its connection.
enum Held {
    Control(ControlAnswer),
    Pooled(Sent<Conn>, Checkin),
}

impl Held {
    fn head(&self) -> &ResponseHead {
        match self {
            Held::Control(answer) => &answer.head,
            Held::Pooled(sent, _) => &sent.head,
        }
    }

    /// The answer handed back under `ending` and through `tee`, whichever plane it came on. A pooled connection goes
    /// back to the pool where the body ended with no byte behind it and the head lets it be kept. A pooled head whose
    /// length lines frame no body ends `ending` as unanswered, answers `Unanswered::Failed` and drops its connection.
    /// The control client refused such a head ahead of its answer.
    fn streamed(self, mut ending: Ending, tee: Option<Tee>) -> Result<Response, Unanswered> {
        let (head, body, kept) = match self {
            Held::Control(ControlAnswer { head, body }) => (head, body, None),
            Held::Pooled(
                Sent {
                    conn,
                    head,
                    leftover,
                    ..
                },
                checkin,
            ) => {
                let framing = match framing(&head) {
                    Ok(framing) => framing,
                    Err(error) => {
                        ending.unanswered();
                        return Err(Unanswered::Failed("undecodable", Some(error.to_string())));
                    }
                };
                let kept = keep_alive(&head, &framing).then_some(checkin);
                (head, BodyReader::new(conn, leftover, framing), kept)
            }
        };
        Ok(answered(head, body, kept, None, ending, tee))
    }
}

/// One send of the call on `plane`: through `control` on the control plane, else over the account's pooled
/// connections.
async fn send(
    relay: &Relay,
    control: &ControlClient,
    plane: Plane,
    account: &AccountRow,
    host: &'static str,
    request: RawRequest,
) -> Result<Held, Unanswered> {
    match plane {
        Plane::Inference => pooled(relay, account, host, &request).await,
        Plane::Control => control
            .send_streaming(
                request,
                host,
                relay.limits.connect_timeout,
                relay.limits.head_timeout,
            )
            .await
            .map(Held::Control)
            .map_err(|failure| {
                Unanswered::Failed(case_of(&failure), detail_of(&failure).map(str::to_owned))
            }),
    }
}

/// Sends the call over `account`'s pooled connections toward `host`, as the model path sends a request, under the
/// connect and head bounds `attempt` holds. A reused connection that died before the request was in it whole is tried
/// once more on a fresh one, and so is a head that the transport refused ahead of its first byte. A connection that
/// could not be opened answers the 502 at once, with no wait and no second try as the model path makes, since a feature
/// call has one account and no failover to go on with, and the client can send the call again. This function sends
/// nothing else twice, since the upstream may have acted on a request that was written. The resend after a 401 is
/// `forward`'s.
async fn pooled(
    relay: &Relay,
    account: &AccountRow,
    host: &'static str,
    request: &RawRequest,
) -> Result<Held, Unanswered> {
    let key = PoolKey {
        account_id: account.id.clone(),
        host: host.to_owned(),
    };
    // A feature call is placed by no routing selection, so no account's token is there to end it: a stop of the
    // account's features refuses its next call, and a stream in flight runs to its own end.
    let never = CancellationToken::new();
    let mut fresh = false;
    loop {
        match attempt(relay, request, &key, fresh, &never).await {
            Ok(sent) => {
                let checkin = Checkin {
                    pool: relay.pool.clone(),
                    key,
                };
                return Ok(Held::Pooled(sent, checkin));
            }
            Err(AttemptFailure::Unsent { connect: false, .. }) if !fresh => fresh = true,
            Err(AttemptFailure::Unsent { detail, .. }) => {
                return Err(Unanswered::Failed("unreachable", Some(detail)));
            }
            Err(AttemptFailure::Lost(text)) => return Err(Unanswered::Failed("cut", Some(text))),
            // The token above never fires, so this cannot arise, and it answers as a loss would.
            Err(AttemptFailure::Canceled) => return Err(Unanswered::Failed("cut", None)),
        }
    }
}

/// The answer with each piece of its body passed on as it arrives and no bound between two, since a session's event
/// stream idles between its events. A read that fails behind the head ends the stream with an error, which ends the
/// caller's connection, and so does a read still waiting at `deadline` where the call has one. `kept`, the pool of a
/// connection that the head lets be kept, takes the connection back where the body ended with no byte behind it. It
/// goes with the stream where the caller left or a read failed, since a half-read connection would hand the account's
/// next call the rest of this one. `ending` takes the head's status and ends with the stream: `forwarded` at the body's
/// end, `failed` at a failed read, and `canceled` where the caller left first. An answer whose body ended at its head
/// ends `forwarded` here, since the server drops such a body unpolled. `tee` sees each piece ahead of its hand-over to
/// the caller, so a grant's token stands before the caller can read its last byte, and the body's clean end ahead of
/// the call's, so a page's token stands before the caller can read the last chunk. A failed read and a caller that
/// left drop it.
pub(super) fn answered(
    head: ResponseHead,
    body: BodyReader<Conn>,
    kept: Option<Checkin>,
    deadline: Option<Instant>,
    mut ending: Ending,
    tee: Option<Tee>,
) -> Response {
    ending.went_back(head.status);
    let (reader, kept) = if body.ended() {
        ending.end(FeatureOutcome::Forwarded);
        // The connection goes back at once, since the server drops the body of a 204 or a 304 unpolled.
        if let Some(checkin) = kept {
            checkin.put(body);
        }
        (None, None)
    } else {
        (Some(body), kept)
    };
    let state = Some((reader, kept, ending, tee));
    let pieces = futures::stream::unfold(state, move |state| async move {
        let (mut reader, kept, mut ending, mut tee) = state?;
        let read = match (reader.as_mut(), deadline) {
            (None, _) => Ok(None),
            (Some(reader), Some(deadline)) => {
                tokio::time::timeout_at(deadline, reader.next_chunk())
                    .await
                    .unwrap_or_else(|_| Err(TransportError::Io(io::ErrorKind::TimedOut.into())))
            }
            (Some(reader), None) => reader.next_chunk().await,
        };
        match read {
            Ok(Some(piece)) => {
                if let Some(tee) = &mut tee {
                    tee.feed(&piece);
                }
                Some((Ok(piece), Some((reader, kept, ending, tee))))
            }
            Ok(None) => {
                if let (Some(checkin), Some(reader)) = (kept, reader) {
                    checkin.put(reader);
                }
                if let Some(tee) = tee {
                    tee.end();
                }
                ending.end(FeatureOutcome::Forwarded);
                None
            }
            Err(error) => {
                ending.end(FeatureOutcome::Failed);
                Some((Err(error), None))
            }
        }
    });
    built(copied_head(&head, |_| false), Body::from_stream(pieces))
}

/// A feature endpoint request as its event names it, taken at its arrival. The key and the feature are set as the
/// checks read them.
#[derive(Clone)]
pub(crate) struct Call {
    pub(crate) feature: Option<&'static str>,
    pub(crate) id: String,
    pub(crate) key_id: Option<String>,
    pub(crate) method: String,
    /// The path without its query, since a query can name what the caller looked for.
    pub(crate) path: String,
    pub(crate) received_at: i64,
    /// Whether the profile's table lists the call as one the client sends as a matter of routine and the router
    /// refuses by design, which puts its refusal's line at DEBUG. The call's event leaves it out.
    pub(crate) routine: bool,
}

impl Call {
    /// The event of the call's `end` at `now`, on the relay's clock.
    pub(crate) fn ended(self, end: FeatureEnd, now: i64) -> Event {
        Event::FeatureCall(FeatureCall {
            duration_ms: u64::try_from(now - self.received_at).unwrap_or(0),
            end,
            id: self.id,
            method: self.method,
            path: self.path,
            received_at: self.received_at,
        })
    }
}

/// The end of a call that went upstream, published once on the bus: with the outcome its answer's stream decides, as
/// unanswered where no upstream head came or the head's length lines frame no body, or as `canceled` where it is
/// dropped while armed, as when the caller left. It arms at the call's send, so a caller that leaves ahead of it leaves
/// no end. A domain check's place rides in it to the end, and the check's DEBUG line reads the outcome it decides.
pub(crate) struct Ending(Option<Open>);

struct Open {
    armed: bool,
    bodies: TaskTracker,
    bus: Option<Bus>,
    call: Call,
    clock: Clock,
    kind: Kind,
    /// The status of the upstream's head that the listener passed on, so a 401 a forced refresh dropped never reaches
    /// it.
    status: Option<u16>,
}

enum Kind {
    DomainCheck(Place),
    Sent {
        account_id: String,
        feature: &'static str,
        key_id: String,
    },
}

impl Ending {
    /// A call of `feature` under the key `key_id` and the account `account_id`.
    pub(crate) fn sent(
        relay: &Relay,
        call: Call,
        account_id: String,
        feature: &'static str,
        key_id: String,
    ) -> Ending {
        Ending::new(
            relay,
            call,
            Kind::Sent {
                account_id,
                feature,
                key_id,
            },
        )
    }

    /// The domain check, which holds `place` of the cap until its end.
    pub(crate) fn domain_check(relay: &Relay, call: Call, place: Place) -> Ending {
        Ending::new(relay, call, Kind::DomainCheck(place))
    }

    fn new(relay: &Relay, call: Call, kind: Kind) -> Ending {
        Ending(Some(Open {
            armed: false,
            bodies: relay.bodies.clone(),
            bus: relay.bus.clone(),
            call,
            clock: relay.clock.clone(),
            kind,
            status: None,
        }))
    }

    pub(super) fn arm(&mut self) {
        if let Some(open) = &mut self.0 {
            open.armed = true;
        }
    }

    pub(super) fn went_back(&mut self, status: u16) {
        if let Some(open) = &mut self.0 {
            open.status = Some(status);
        }
    }

    /// The end of a call that no upstream head answered or whose head's length lines frame no body, which the 502
    /// answers. It counts armed or not, since the token manager's own failure answers that 502 too.
    pub(super) fn unanswered(&mut self) {
        if let Some(open) = self.0.take() {
            open.publish(FeatureOutcome::Failed, Some(UPSTREAM_UNREACHABLE.code));
        }
    }

    /// The end the answer read. A later end and the drop publish nothing.
    pub(super) fn end(&mut self, outcome: FeatureOutcome) {
        if let Some(open) = self.0.take() {
            open.ended_line(outcome);
            open.publish(outcome, None);
        }
    }

    /// Ends the call with no end of this guard's, for a caller that publishes a refusal in its place.
    pub(super) fn withdraw(mut self) {
        self.0.take();
    }
}

impl Drop for Ending {
    fn drop(&mut self) {
        if let Some(open) = self.0.take().filter(|open| open.armed) {
            open.ended_line(FeatureOutcome::Canceled);
            open.publish(FeatureOutcome::Canceled, None);
        }
    }
}

impl Open {
    /// The domain check's DEBUG line at its end, with the path alone since the query names the domain. A keyed call
    /// writes none at its end.
    fn ended_line(&self, outcome: FeatureOutcome) {
        if let Kind::DomainCheck(_) = self.kind {
            tracing::debug!(
                outcome = outcome.as_str(),
                method = self.call.method.as_str(),
                path = self.call.path.as_str(),
                key = UNATTRIBUTED_POOL,
                "a domain check ended"
            );
        }
    }

    fn publish(self, outcome: FeatureOutcome, error_code: Option<&'static str>) {
        let Open {
            bodies,
            bus,
            call,
            clock,
            kind,
            status,
            ..
        } = self;
        let end = match kind {
            Kind::DomainCheck(place) => {
                drop(place);
                FeatureEnd::DomainCheck { outcome }
            }
            Kind::Sent {
                account_id,
                feature,
                key_id,
            } => FeatureEnd::Sent {
                account_id,
                error_code,
                feature,
                key_id,
                outcome,
                status,
            },
        };
        let Some(bus) = bus else {
            return;
        };
        let event = call.ended(end, clock());
        publish_from_drop(&bodies, bus, event, false, None);
    }
}

/// The word of a failed send's case, which the answer does not tell apart.
pub(super) fn case_of(failure: &StreamFailure) -> &'static str {
    match failure {
        StreamFailure::Cut(_) => "cut",
        StreamFailure::Stalled => "stalled",
        StreamFailure::Undecodable(_) => "undecodable",
        StreamFailure::Unreachable(_) => "unreachable",
    }
}

/// The text of a failed send for the WARN line, `None` for a stall, which has none, and for a head that could not be
/// read, whose text can describe that head.
pub(super) fn detail_of(failure: &StreamFailure) -> Option<&str> {
    match failure {
        StreamFailure::Cut(text) | StreamFailure::Unreachable(text) => Some(text),
        StreamFailure::Stalled | StreamFailure::Undecodable(_) => None,
    }
}
