//! The ways an upstream answer goes to the caller, streamed or whole.

use std::sync::Arc;

use axum::body::Body;
use axum::http::response::Builder;
use axum::http::{HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use phoebis_bus::{ResponseChunk, ResponseFacts, Usage};
use phoebis_transport::decode::{decoder, encoding, Encoding};
use phoebis_transport::pool::Conn;
use phoebis_transport::response::{BodyReader, ResponseHead};
use phoebis_transport::TransportError;
use tokio_util::sync::CancellationToken;

use super::guards::{Guards, REFUSED, TRANSPORT_ERROR};
use super::trace::Trace;
use super::{with_outcome, Relay, RelayOutcome, LOG_TARGET};
use crate::classify::filed_error_type;
use crate::headers::starts_with_ignoring_case;
use crate::hold::{Inspect, INSPECT_BUFFER};
use crate::observe::answer_from_json;
use crate::sse::SkippingParser;
use crate::stream::{
    relay_body, AffinityFacts, BodyRead, Checkin, HeldText, OnError, OnMessageId, Publish, Relayed,
    Renewal, Waiting,
};

/// Upstream response headers the relay keeps to itself: the connection and framing ones describe the upstream
/// hop, and the framing no longer matches the body the caller is sent; the upstream's own identity and cookies
/// name the account behind the key, never the key holder.
const NOT_FORWARDED: &[&str] = &[
    "anthropic-organization-id",
    "connection",
    "content-length",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "set-cookie",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// The upstream's rate-limit header families, hidden from every committed answer so an organization's standing
/// never reads as the key holder's own: the unified family and the API-key bucket family under the first
/// prefix, the fast-token family under the second. A rate limit keeps them, a 429 or a 200 whose first event is a
/// `rate_limit_error`, so the client's continue arms on the reset the upstream named.
const RATE_LIMIT_FAMILY_PREFIXES: [&str; 2] = [
    crate::ratelimit::BUCKET_PREFIX,
    crate::ratelimit::FAST_PREFIX,
];

/// The upstream's word for an answer forwarded with its `status`, `None` below 400: the `error.type` that
/// `filed_error_type` reads off `body`, else `upstream_<status>`.
pub(crate) fn upstream_code(status: u16, body: Option<&[u8]>) -> Option<String> {
    (status >= 400).then(|| {
        body.and_then(filed_error_type)
            .unwrap_or_else(|| format!("upstream_{status}"))
    })
}

impl Relay {
    /// Runs the reports a full mailbox left waiting on a task the shutdown waits on, which holds the request's guards
    /// until they are queued: the client's answer never waits on the router, and the account tickets still bound
    /// the reports a parked loop can hold. Called ahead of the completion's wait, since a client that leaves during
    /// it drops the handler with each report the handler still holds. The calling function holds the returned guards
    /// to its end, so they drop at the later of that end and the queueing of the last report, and a request whose
    /// reports are queued during the completion's wait still counts against its account.
    pub(super) fn after_answer(&self, waiting: Waiting, guards: Guards) -> Arc<Guards> {
        let guards = Arc::new(guards);
        if !waiting.is_empty() {
            let held = guards.clone();
            self.bodies.spawn(async move {
                waiting.land().await;
                drop(held);
            });
        }
        guards
    }

    /// The answer to an upstream response that fails at `stage`, ahead of its first byte to the client.
    async fn unforwardable(
        &self,
        trace: &Trace,
        guards: &mut Guards,
        error: &TransportError,
        outcome: RelayOutcome,
        stage: &'static str,
    ) -> Response {
        tracing::warn!(
            target: LOG_TARGET,
            %error,
            "the upstream response cannot be {stage}",
        );
        guards.ended(Some(TRANSPORT_ERROR));
        self.unreadable(trace, error, outcome).await
    }

    pub(super) async fn stream(&self, forward: Forward<'_>) -> Response {
        let Forward {
            affinity,
            cancel,
            checkin,
            mut guards,
            head,
            held,
            incarnation,
            on_error,
            on_message_id,
            outcome,
            prefix,
            rate_limit_event,
            reader,
            renewal,
            trace,
        } = forward;
        let (builder, coding) = match forward_head(head, rate_limit_event) {
            Ok(parts) => parts,
            Err(error) => {
                return self
                    .unforwardable(trace, &mut guards, &error, outcome, "forwarded")
                    .await;
            }
        };
        let decoder = (!matches!(coding, Encoding::Identity)).then(|| decoder(coding));
        let event_stream = is_event_stream(head);
        // A held stream was decoded and parsed up to its commit by the hold, so the bus copy goes on from there
        // with the hold's parser.
        let handover = match held {
            Some(Inspect {
                decoder: hold_decoder,
                parser,
                read: Some(read),
            }) => {
                let text = match hold_decoder {
                    Some(_) => read.text.freeze(),
                    None => prefix.clone(),
                };
                Some((
                    parser,
                    HeldText {
                        text,
                        events: read.events,
                    },
                ))
            }
            _ => None,
        };
        // The body completes on its own path, a client that leaves mid-body included, so the handler's guard stands
        // down here, before the body takes its copy of the trace.
        trace.disarm_completion();
        // Without a bus every emit and the completion are no-ops; a hook with no bus still needs the parse run
        // for it, a committed 200 needs it too, since the served-model check reads the answer, and so does a
        // renewal, which carries the usage the parse assembles.
        let publish = (trace.bus_attached()
            || on_message_id.is_some()
            || head.status == 200
            || renewal.is_some()
            || affinity.is_some())
        .then(|| {
            // A copy that stopped following the stream, and a body no hold read, are read afresh.
            let (parser, held) = match handover {
                Some((parser, held)) => (
                    event_stream.then_some(parser.into_skipping(INSPECT_BUFFER)),
                    Some(held),
                ),
                None => (
                    event_stream.then(|| SkippingParser::new(INSPECT_BUFFER)),
                    None,
                ),
            };
            Publish {
                trace: trace.detached(),
                clock: self.clock.clone(),
                outcome: outcome.clone(),
                incarnation,
                catalog: self.catalog.clone(),
                credits: self.credits.clone(),
                read: match parser {
                    Some(parser) => BodyRead::Events(parser),
                    // A committed JSON answer is inspected for its usage block, and a rejection for its error type.
                    // Nothing reads the copy of another answer.
                    None if head.status == 200 => BodyRead::Json {
                        body: Vec::new(),
                        bound: self.limits.max_request_bytes,
                    },
                    None if head.status >= 400 => BodyRead::Rejection(Vec::new()),
                    None => BodyRead::Unread,
                },
                held,
                on_error,
                usage: Usage::default(),
                response: ResponseFacts::default(),
                index: 0,
                bytes: 0,
                first_content_at: None,
                saw_tool_use: false,
                stream_error: None,
                saw_stop: false,
                status: head.status,
                message_id: None,
                on_message_id,
                renewal,
                affinity,
            }
        });
        let body = relay_body(
            Relayed {
                cancel,
                checkin,
                decoder,
                guards,
                idle_timeout: self.limits.idle_timeout,
                prefix,
                publish,
                reader,
            },
            &self.bodies,
        );
        with_outcome(built(builder, body), outcome)
    }

    /// `decoded` is the drained body as `respond` decoded it. `renewal` is sent once the answer's usage is read,
    /// beside the completion. `guards` are the request's counts, which a report the full mailbox makes wait holds on
    /// its task until it is queued.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn forward_buffered(
        &self,
        trace: &Trace,
        head: &ResponseHead,
        decoded: Result<Bytes, TransportError>,
        outcome: RelayOutcome,
        renewal: Option<Renewal>,
        affinity: Option<AffinityFacts>,
        mut guards: Guards,
    ) -> Response {
        // A buffered answer is never an event stream, so its status alone says whether it is a rate limit.
        let builder = match forward_head(head, false) {
            Ok((builder, _)) => builder,
            Err(error) => {
                return self
                    .unforwardable(trace, &mut guards, &error, outcome, "forwarded")
                    .await;
            }
        };
        let payload = match decoded {
            Ok(payload) => payload,
            Err(error) => {
                return self
                    .unforwardable(trace, &mut guards, &error, outcome, "decoded")
                    .await;
            }
        };
        // The chunk is the decoded body the caller receives, since a consumer of a chunk was promised text.
        trace.publish_chunk(ResponseChunk {
            request_id: trace.request_id.clone(),
            attempt: outcome.attempt,
            index: 0,
            body: payload.clone(),
            phase: None,
        });
        // Only the error statuses `respond` drains (400, 401, 403, 404, 429) reach here, a 200 being read by the body
        // task, and the 200 arm guards a caller that would buffer one, whose usage still counts.
        let answer = (head.status == 200)
            .then(|| answer_from_json(&payload, &[], outcome.diagnostics_named));
        let (usage, facts) = match answer {
            Some(answer) => (Some(answer.usage), answer.response),
            None => (None, ResponseFacts::default()),
        };
        let mut waiting = Waiting::default();
        if let Some(renewal) = renewal {
            renewal.send(
                (self.clock)(),
                head.status,
                usage.as_ref(),
                &facts,
                true,
                &mut waiting,
            );
        }
        let usage_sent = match affinity {
            // A drained error names no answer.
            Some(affinity) => affinity.send(
                (self.clock)(),
                head.status,
                usage.as_ref(),
                &facts,
                None,
                &mut waiting,
            ),
            None => false,
        };
        // A committed usage releases the request's booking itself, and a buffered answer without one is a rejection
        // the relay forwards.
        guards.ended((!usage_sent).then_some(REFUSED));
        let _guards = self.after_answer(waiting, guards);
        let response = built(builder, Body::from(payload.clone()));
        // Not built through `self.answer`: that helper carries no relayed chunks for every other caller, but
        // this path published one above, and a bus that drops it must be detectable rather than uncounted.
        trace
            .complete(
                &outcome,
                response.status().as_u16(),
                usage,
                facts,
                None,
                Some(payload.len() as u64),
                Some(1),
                None,
                upstream_code(head.status, Some(&payload)),
                // An error document carries no message `id`.
                None,
                0,
                None,
                (self.clock)(),
            )
            .await;
        with_outcome(response, outcome)
    }
}

/// A response whose head is settled and whose body is still on the wire.
pub(super) struct Forward<'a> {
    /// The conversation report a committed answer sends, beside the renewal; `None` for a rejection.
    pub(super) affinity: Option<AffinityFacts>,
    pub(super) cancel: CancellationToken,
    /// The pool a cleanly ended body hands its connection back to, `None` where the connection closes with the body.
    pub(super) checkin: Option<Checkin>,
    /// The response's in-flight counts, which ride the body to its end.
    pub(super) guards: Guards,
    pub(super) head: &'a ResponseHead,
    /// The pre-commit hold's read of a held stream, whose parser the bus copy goes on with.
    pub(super) held: Option<Inspect>,
    /// The serving account's incarnation, which a refusal's fallback credit token is recorded under.
    pub(super) incarnation: u64,
    /// Set for a committed stream, which is watched for a rate-limit error arriving after the commit.
    pub(super) on_error: Option<OnError>,
    pub(super) on_message_id: Option<OnMessageId>,
    pub(super) outcome: RelayOutcome,
    pub(super) prefix: Bytes,
    /// Set where a held 200's first event is a `rate_limit_error`: that answer is the upstream's rate limit as a
    /// 429 is, so it keeps the rate-limit families.
    pub(super) rate_limit_event: bool,
    pub(super) reader: BodyReader<Conn>,
    /// A pinned request's report, sent when the body ends: a committed answer's renewal, or the release of a
    /// pin its own rejection ends.
    pub(super) renewal: Option<Renewal>,
    pub(super) trace: &'a Trace,
}

/// A media type compares case-insensitively, so the hold and the bus copy read a stream however the upstream
/// capitalizes its content type.
pub(super) fn is_event_stream(head: &ResponseHead) -> bool {
    head.get("content-type")
        .is_some_and(|v| starts_with_ignoring_case(v, "text/event-stream"))
}

/// Every coded body is decoded for the forward and `content-encoding` dropped, whatever the caller accepts, so the
/// relay's parser reads every answer and the client always receives identity. `rate_limit_event` marks a 200 whose
/// first event is a `rate_limit_error`, which keeps the rate-limit families as a 429 does.
fn forward_head(
    head: &ResponseHead,
    rate_limit_event: bool,
) -> Result<(Builder, Encoding), TransportError> {
    let upstream = encoding(head)?;
    // The relay's own read of the families (`ratelimit.rs`) already ran on the upstream head; hiding them
    // from the caller changes nothing it saw.
    let hide_rate_limits = head.status != 429 && !rate_limit_event;
    let builder = copied_head(head, |name| {
        name.eq_ignore_ascii_case("content-encoding")
            || (hide_rate_limits
                && RATE_LIMIT_FAMILY_PREFIXES
                    .iter()
                    .any(|p| starts_with_ignoring_case(name, p)))
    });
    Ok((builder, upstream))
}

/// The head a caller gets: the upstream's status and each of its lines whose name neither `NOT_FORWARDED` nor `skip`
/// holds. A line that does not parse is left out, and the head adds no line.
pub(crate) fn copied_head(head: &ResponseHead, skip: impl Fn(&str) -> bool) -> Builder {
    let mut builder = Response::builder()
        .status(StatusCode::from_u16(head.status).unwrap_or(StatusCode::BAD_GATEWAY));
    for (name, value) in &head.headers {
        if NOT_FORWARDED.iter().any(|n| name.eq_ignore_ascii_case(n)) || skip(name) {
            continue;
        }
        builder = with_line(builder, name, value);
    }
    builder
}

/// `builder` with the line `name: value` where both parse, else `builder` as it was.
pub(crate) fn with_line(builder: Builder, name: &str, value: &str) -> Builder {
    let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) else {
        return builder;
    };
    builder.header(name, value)
}

pub(crate) fn built(builder: Builder, body: Body) -> Response {
    builder
        .body(body)
        // The status is a validated `StatusCode` and every header was parsed before it was added.
        .expect("a forwarded response head is always well formed")
}
