//! Upstream connection lifecycle and the piece-by-piece relay of a response body.

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use bytes::{Bytes, BytesMut};
use futures::future::BoxFuture;
use phoebis_bus::{
    InputTransformation, Interruption, Kind, Outcome, Phase, ResponseChunk, ResponseFacts, Usage,
};
use phoebis_oauth::Clock;
use phoebis_routing::{
    AffinityReport, DroppedBlocks, Generations, Judged, PinRef, PinUsage, RenewalEnd, Report,
    RouterHandle,
};
use phoebis_transport::decode::Decoder;
use phoebis_transport::pool::{Conn, Pool, PoolKey};
use phoebis_transport::response::BodyReader;
use phoebis_transport::TransportError;
use tokio::io::AsyncRead;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::catalog::CatalogService;
use crate::credit::CreditStore;
use crate::dispatch::until_canceled;
use crate::errors::{
    Failure, ACCOUNT_CANCELED_CODE, UPSTREAM_CUT, UPSTREAM_STALLED, UPSTREAM_UNDECODABLE,
};
use crate::hold::INSPECT_BUFFER;
use crate::identity::PendingReports;
use crate::memory::{MemoryHolder, MemoryKey, SessionMemory};
use crate::messages::{
    cut_code, upstream_code, Completion, Guards, RelayOutcome, Trace, CANCELED, REFUSED,
    TRANSPORT_ERROR,
};
use crate::observe::{answer_from_json, is_tool_use_delta, Answer};
use crate::sse::{SkippingParser, SseEvent};

/// Chunks held between the upstream reader and the caller's socket. Deep enough that a caller pausing for a
/// moment does not stall the read loop, shallow enough that a caller that stops reading still pushes back on
/// the upstream instead of letting the response pile up in memory.
const CHANNEL_DEPTH: usize = 64;

/// Cap on a response the relay reads before it can decide what to do with it, and on the decoded copy a
/// compressed rejection is classified from: a 400, 401, 403, 404 or 429 is classified from its first 64 KiB, and a
/// larger body is forwarded after the prefix when the verdict forwards it.
pub(crate) const MAX_BUFFERED_BODY: usize = 64 * 1024;

/// The four ways a body ends short, the request row's `error_code`: under `incomplete` on a 200, and a cut, a stall
/// or a body that does not decode under `failed` on any other status.
pub const STREAM_CUT: &str = "stream_cut";
pub const STREAM_INCOMPLETE: &str = "stream_incomplete";
pub const STREAM_STALLED: &str = "stream_stalled";
pub const STREAM_UNDECODABLE: &str = "stream_undecodable";

/// Per-chunk bound on what a decoder may hand back for one upstream chunk: an 8 KiB compressed chunk can
/// expand into hundreds of MiB in a single call without this, whatever the caller does with the result after.
/// It is a budget against the 8 KiB reads the transport fills at a time, not against a whole body: at
/// deflate's compression ceiling one wire chunk can still decode past it, and the body ends with an error there
/// rather than a silently shortened chunk.
pub(crate) const STREAM_DECODED_CHUNK_MAX: usize = 1 << 20;

/// Reports what a post-commit error event means for routing, through the body's `Waiting`, so a report the full
/// mailbox refuses waits behind the client's answer and ahead of the answer's own end reports.
pub(crate) type OnError = Box<dyn FnOnce(Bytes, &mut Waiting) + Send>;

/// What an answer runs once it is committed. A rejection that is forwarded without a commit runs none of it.
#[derive(Default)]
pub(crate) struct Committed {
    /// The report on the answer's conversation, sent beside the renewal.
    pub affinity: Option<AffinityFacts>,
    pub memory: Option<AnswerMemory>,
    /// Fired once, on the first `error` event after the commit. Set for a held stream alone.
    pub on_error: Option<OnError>,
    /// The report on the answer's pin, sent with the usage that `Publish::finish` assembled: a renewal, or the release
    /// of a pin that a committed rejection ends.
    pub renewal: Option<Renewal>,
}

/// What an answer writes into the session memory for its conversation's next turn. Each write is taken as it runs, so
/// it runs once, and it reads the clock there, so a slow body never moves `last_seen` back to the head's clock.
pub(crate) struct AnswerMemory {
    pub account_id: String,
    pub clock: Clock,
    pub holder: MemoryHolder,
    pub key: MemoryKey,
    pub memory: Arc<SessionMemory>,
    /// The model as the wire spelled it, under which the message id is remembered. `None` where the answer's id is not
    /// remembered.
    pub model: Option<String>,
    /// The previous request id that a whole answer leaves, the inner `None` clearing it. `None` where the answer leaves
    /// it as it is.
    pub previous: Option<Option<String>>,
}

impl AnswerMemory {
    /// Awaited on the body task the moment the id is known, before the next piece goes out: the caller's next request
    /// reads the id before this body has finished, and a shutdown flush carries it. The restore is a store read only
    /// on a miss.
    async fn message_id(&mut self, id: &str) {
        if let Some(model) = self.model.take() {
            let now = (self.clock)();
            self.memory
                .record_message_id(&self.key, &self.account_id, self.holder, &model, id, now)
                .await;
        }
    }

    /// Awaited on the body task where the answer has arrived whole, ahead of the piece that ends it for the client: a
    /// stream that saw its stop and no error, or any other body of a 2xx read to its end.
    async fn whole(&mut self) {
        if let Some(previous) = self.previous.take() {
            let now = (self.clock)();
            self.memory
                .set_request_id(
                    &self.key,
                    &self.account_id,
                    self.holder,
                    previous.as_deref(),
                    now,
                )
                .await;
        }
    }
}

/// The held bytes of a stream as the pre-commit hold read them: their text and the events the hold took from them,
/// the committing one last. The bus copy publishes these rather than decoding and parsing the held bytes again.
pub(crate) struct HeldText {
    pub text: Bytes,
    pub events: Vec<SseEvent>,
}

/// The reports an answer could not hand the router at once, in the order it made them. Each report takes a mailbox
/// slot where it is made while the router keeps up, so an affinity number is filed and a cooldown is in force before
/// the client reads the answer's end. From the first report a full mailbox refuses, that one and every later one wait
/// here. The body task awaits a stream's waiting reports after the client's answer, and the task of
/// `Relay::after_answer` awaits those of an answer the relay holds whole, each holding the request's guards until they
/// are queued. A drop discards what waits.
#[derive(Default)]
pub(crate) struct Waiting(Vec<BoxFuture<'static, ()>>);

impl Waiting {
    /// Hands `report` to the router now when its mailbox has a slot and nothing of this answer waits ahead of it,
    /// answering what `RouterHandle::report` does; otherwise answers the report back for `wait`.
    pub(crate) fn try_now(
        &self,
        router: &RouterHandle,
        report: Report,
    ) -> Result<Option<u64>, Box<Report>> {
        if self.0.is_empty() {
            router.try_report(report)
        } else {
            Err(Box::new(report))
        }
    }

    /// `try_now`, and behind the waiting reports when it cannot go now.
    pub(crate) fn send(&mut self, router: &RouterHandle, report: Report) {
        if let Err(report) = self.try_now(router, report) {
            let router = router.clone();
            self.wait(async move {
                router.report(*report).await;
            });
        }
    }

    pub(crate) fn wait(&mut self, report: impl Future<Output = ()> + Send + 'static) {
        self.0.push(Box::pin(report));
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Awaits each waiting report in order.
    pub(crate) async fn land(self) {
        for report in self.0 {
            report.await;
        }
    }
}

/// What the bus copy reads of a body, one of three exclusive ways.
pub(crate) enum BodyRead {
    /// Parses an event stream for phases. The parser skips an event past its bound and keeps parsing, so an oversized
    /// event costs a bounded buffer and its own phase while the events after it still reach the completion. A held
    /// stream's is the hold's own, already past the held events.
    Events(SkippingParser),
    /// The decoded copy of a committed body that is not an event stream, kept up to the request bound so its usage
    /// block can be read at the end.
    Json {
        body: Vec<u8>,
        /// `Limits.max_request_bytes`, so the usage of any answer the router would accept as a request is read.
        bound: usize,
    },
    /// The first `MAX_BUFFERED_BODY` bytes of the decoded copy of a rejection that is no event stream, which the
    /// completion reads the upstream's error type off.
    Rejection(Vec<u8>),
    /// Nothing is read: a JSON answer past the bound, and an answer that is no event stream, no 200 and no rejection.
    Unread,
}

/// What the body task tells the bus as the body goes by: every decoded piece as a chunk, the SSE phases it
/// carries, and the completion once the body has ended one way or another.
pub(crate) struct Publish {
    pub trace: Trace,
    pub clock: Clock,
    pub committed: Committed,
    pub outcome: RelayOutcome,
    /// The serving account's incarnation, which a refusal's fallback credit token is recorded under, so a holder
    /// created again under the id takes no credit.
    pub incarnation: u64,
    /// Notified once the answer's model is known, so a snapshot the router did not resolve to triggers a
    /// bounded refresh of the account that served it.
    pub catalog: Arc<CatalogService>,
    /// Where a refusal's fallback credit token is recorded for the serving account, which the selection of the body
    /// carrying the token reads.
    pub credits: Arc<CreditStore>,
    /// What the copy reads of the decoded body.
    pub read: BodyRead,
    /// The held bytes' text and events when the hold handed its parser over, taken by the prefix.
    pub held: Option<HeldText>,
    pub usage: Usage,
    pub response: ResponseFacts,
    pub index: u32,
    pub bytes: u64,
    pub first_content_at: Option<i64>,
    pub saw_tool_use: bool,
    /// The code that an SSE `error` event seen after the head files (`filed_error_type`, else `error`), which turns a
    /// clean end into a failure.
    pub stream_error: Option<String>,
    /// Whether the parser saw `message_stop`, without which a clean end of a stream is one the upstream cut short.
    pub saw_stop: bool,
    /// The id of the message this response carries, once `message_start` or the JSON answer named it.
    pub message_id: Option<String>,
}

/// A pinned answer's report on its pin, sent once the answer has ended and its usage is known: a renewal, or
/// the release of a pin its own request created and a client error ended.
pub(crate) struct Renewal {
    pub router: RouterHandle,
    pub pin: PinRef,
    /// Which sent the request: a keepalive probe, a token count or the client's own inference request.
    pub kind: Kind,
    pub cache_ttl_ms: i64,
    /// Whether this request created the pin rather than renewing one that already served.
    pub fresh: bool,
    /// The request's class, which with the answer's stop reason tells what the answer's end ended.
    pub class: TurnClass,
    /// The attempt's (incarnation, lifecycle, credential) generations, which fence a release.
    pub generations: Generations,
}

/// The class that a request's `x-claude-code-request-class` header names, which tells a renewal what the answer's
/// end ended and the session memory what a whole answer does to the previous request id.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnClass {
    /// A compaction call: an answer that ends whole with a stop reason marks the pin for the agent's next turn.
    Compaction,
    /// A main turn: its stream's end is the turn's end the router notes for the classifier call that follows.
    Main,
    /// Any other class, or no header: the answer ends no turn.
    Other,
    /// A subagent's turn: it ends as a `Main` turn does, and an answer that stops with `end_turn` ends the agent too.
    Subagent,
    /// A workflow's turn: its answer joins a transcript as a `Main` turn's does, and it ends no turn that the router
    /// notes.
    Workflow,
}

impl TurnClass {
    pub(crate) fn of(class: Option<&str>) -> TurnClass {
        match class {
            Some("compaction") => TurnClass::Compaction,
            Some("main") => TurnClass::Main,
            Some("subagent") => TurnClass::Subagent,
            Some("workflow") => TurnClass::Workflow,
            _ => TurnClass::Other,
        }
    }
}

/// The client errors that end a pin their own request created: the pin never served, so keeping it would hold
/// the session to an account on no evidence. A 429 is the cooldown path's, except the one for the long context, which
/// cools nothing and keeps the pin as a 5xx does.
const RELEASING_STATUSES: [u16; 4] = [400, 401, 403, 404];

impl Renewal {
    /// Whether an answer of `status` releases the pin instead of renewing it.
    pub(crate) fn releases(&self, status: u16) -> bool {
        self.fresh && RELEASING_STATUSES.contains(&status)
    }

    /// The release of the pin, for an answer whose status `releases` holds.
    pub(crate) fn release(self, waiting: &mut Waiting) {
        waiting.send(
            &self.router,
            Report::PinReleased {
                pin: self.pin,
                generations: self.generations,
            },
        );
    }

    /// `complete` says the answer arrived whole: a stream that ended clean after its stop, or a body decoded whole.
    pub(crate) fn send(
        self,
        now: i64,
        status: u16,
        usage: Option<&Usage>,
        response: &ResponseFacts,
        complete: bool,
        waiting: &mut Waiting,
    ) {
        if self.releases(status) {
            return self.release(waiting);
        }
        // A token count writes no cache, so its answer renews nothing. A client error on a pin it created still takes
        // the release above.
        if self.kind == Kind::CountTokens {
            return;
        }
        let keepalive = self.kind == Kind::Probe;
        // A probe's renewal counts as a refresh of the lane the probe was sent on, and an answer that names no cache
        // read and no cache write refreshed nothing.
        if keepalive && prefix_tokens(usage) == 0 {
            return;
        }
        // A probe replays another request's class and its answer the turn's stop reason, so it ends no turn and no
        // agent, and its replay of a compaction call marks nothing.
        let turn_end = match self.class {
            _ if keepalive => RenewalEnd::NoTurn,
            TurnClass::Subagent if response.stop_reason.as_deref() == Some("end_turn") => {
                RenewalEnd::AgentEnded
            }
            TurnClass::Main | TurnClass::Subagent => RenewalEnd::Turn,
            TurnClass::Compaction if complete && response.stop_reason.is_some() => {
                RenewalEnd::Compacted
            }
            TurnClass::Compaction | TurnClass::Other | TurnClass::Workflow => RenewalEnd::NoTurn,
        };
        waiting.send(
            &self.router,
            Report::PinRenewed {
                pin: self.pin,
                now,
                usage: usage.map(pin_usage),
                keepalive,
                cache_ttl_ms: self.cache_ttl_ms,
                fast: response.speed.as_deref() == Some("fast"),
                turn_end,
                thinking_tokens: usage.and_then(|u| u.thinking_tokens),
                input_transformations: response.input_transformations.as_ref().map(dropped_blocks),
            },
        );
    }
}

/// A completed inference or probe answer's report on its conversation: built at the commit beside the renewal
/// with every fact the request knows, completed and sent as `Report::Affinity` once the answer has ended and its
/// message id and usage are known. Built for a pinned and an unpinned request alike, so it also carries the
/// answer's usage to the router's window prediction. A token count builds none: it writes no cache.
pub(crate) struct AffinityFacts {
    pub router: RouterHandle,
    /// Where the report's sequence is filed for the conversation's next turn to wait on.
    pub pending: Arc<PendingReports>,
    /// The request's entrypoint as the identity read it, what the usage report's charge prices under: `None` for a
    /// client that is not Claude Code.
    pub entrypoint: Option<String>,
    /// The client's classifier call's charge and judged pin (`Selection::judged`), `None` for every other request.
    /// Under `On`, the call on the account its judged turn ended on, its usage report charges no plan window, and under
    /// `Off` it charges as any call. The usage folds into the judged pin's classifier copy where the call ran on that
    /// pin's account.
    pub judged: Option<Judged>,
    /// Whether the answer's id is remembered: the leg carried or received the member and is not a probe, whose
    /// answer belongs to the turn it replayed.
    pub remembers: bool,
    /// The report with the facts of the answer at rest, which `send` fills once the answer has ended.
    pub report: AffinityReport,
}

impl AffinityFacts {
    /// Sends `Report::Usage` for the `usage`, which a caller hands only where the answer held one, then converts into
    /// `AffinityReport` (`cache_touched` and `prefix_tokens` from the usage's three cache fields, false and 0 without
    /// them) and sends `Report::Affinity` through `waiting`, filing the sequence it took in `pending` once it has one.
    /// Answers whether the usage went out, which is what releases the request's booking.
    pub(crate) fn send(
        mut self,
        now: i64,
        usage: Option<&Usage>,
        response: &ResponseFacts,
        message_id: Option<String>,
        waiting: &mut Waiting,
    ) -> bool {
        let mut usage_sent = false;
        if let Some(counted) = usage {
            // The report names the executor's model alone, so no burn takes an advisor's tokens.
            waiting.send(
                &self.router,
                Report::Usage {
                    account_id: self.report.account_id.clone(),
                    at: now,
                    canonical_model: self.report.canonical_model.clone(),
                    incarnation: self.report.incarnation,
                    usage: pin_usage(counted),
                    fast: response.speed.as_deref() == Some("fast"),
                    judged: self.judged,
                    request_id: self.report.request_id.clone(),
                    attempt: self.report.attempt,
                    entrypoint: self.entrypoint,
                },
            );
            usage_sent = true;
        }
        let prefix_tokens = prefix_tokens(usage);
        self.report.cache_touched = prefix_tokens > 0;
        self.report.prefix_tokens = prefix_tokens;
        self.report.now = now;
        self.report.cache_write_5m_tokens = usage.and_then(|u| u.cache_write_5m_tokens);
        self.report.cache_write_1h_tokens = usage.and_then(|u| u.cache_write_1h_tokens);
        self.report.message_id = message_id.filter(|_| self.remembers);
        // The identifier the next turn's wait reads this conversation by.
        let session_id = self.report.root.clone();
        let (router, pending, key_id, key_generation) = (
            self.router,
            self.pending,
            self.report.key_id.clone(),
            self.report.key_generation,
        );
        let file = move |router: &RouterHandle, seq: Option<u64>| {
            if let Some(seq) = seq {
                pending.record(
                    &key_id,
                    key_generation,
                    &session_id,
                    seq,
                    router.applied_report(),
                );
            }
        };
        match waiting.try_now(&router, Report::Affinity(self.report)) {
            Ok(seq) => file(&router, seq),
            Err(report) => waiting.wait(async move {
                let seq = router.report(*report).await;
                file(&router, seq);
            }),
        }
        usage_sent
    }
}

/// The tokens that the answer read from the cache or wrote to it, 0 where it touched none.
fn prefix_tokens(usage: Option<&Usage>) -> u64 {
    let cached = |field: fn(&Usage) -> Option<u64>| usage.and_then(field).unwrap_or(0);
    cached(|u| u.cache_read_tokens)
        + cached(|u| u.cache_write_5m_tokens)
        + cached(|u| u.cache_write_1h_tokens)
}

fn pin_usage(usage: &Usage) -> PinUsage {
    PinUsage {
        input: usage.input_tokens.unwrap_or(0),
        cache_read: usage.cache_read_tokens.unwrap_or(0),
        write_5m: usage.cache_write_5m_tokens.unwrap_or(0),
        write_1h: usage.cache_write_1h_tokens.unwrap_or(0),
        output: usage.output_tokens.unwrap_or(0),
    }
}

fn dropped_blocks(map: &BTreeMap<String, InputTransformation>) -> BTreeMap<String, DroppedBlocks> {
    map.iter()
        .map(|(key, dropped)| {
            (
                key.clone(),
                DroppedBlocks {
                    blocks: dropped.blocks,
                    first_message: dropped.first_message,
                },
            )
        })
        .collect()
}

impl Publish {
    /// The bytes the body starts with: a held stream's as the hold read them, any other prefix as a chunk.
    async fn prefix(&mut self, piece: &Bytes, waiting: &mut Waiting) {
        let Some(held) = self.held.take() else {
            return self.chunk(piece, waiting).await;
        };
        self.bytes += piece.len() as u64;
        // The held events were the verdict's to read, the committing one among them; only what follows them is
        // watched for a late error.
        let on_error = self.committed.on_error.take();
        let mut phases: Vec<Phase> = held
            .events
            .iter()
            .filter_map(|event| self.phase_of(event, waiting))
            .collect();
        self.committed.on_error = on_error;
        phases.extend(self.parsed(waiting));
        self.emit_phases(held.text, phases);
        self.fire_pending_hook().await;
    }

    /// `piece` is what the caller is sent, the decoded text.
    async fn chunk(&mut self, piece: &Bytes, waiting: &mut Waiting) {
        self.bytes += piece.len() as u64;
        let text = piece.clone();
        if let BodyRead::Json { body, bound } = &mut self.read {
            if body.len() + text.len() > *bound {
                // Past the bound nothing is read; the usage stays unknown rather than half parsed.
                self.read = BodyRead::Unread;
            } else {
                body.extend_from_slice(&text);
            }
        }
        // The prefix is kept past the bound, since the textual scan reads a type off a cut body.
        if let BodyRead::Rejection(body) = &mut self.read {
            let room = MAX_BUFFERED_BODY.saturating_sub(body.len());
            body.extend_from_slice(&text[..text.len().min(room)]);
        }
        let phases = self.phases(&text, waiting);
        self.emit_phases(text, phases);
        self.fire_pending_hook().await;
    }

    fn emit_phases(&mut self, text: Bytes, phases: Vec<Phase>) {
        let mut phases = phases.into_iter();
        let first = phases.next();
        self.emit(text, first);
        // A piece that carried several phase events: the rest go out as empty chunks with their phase.
        for phase in phases {
            self.emit(Bytes::new(), Some(phase));
        }
    }

    fn emit(&mut self, body: Bytes, phase: Option<Phase>) {
        self.trace.publish_chunk(ResponseChunk {
            request_id: self.trace.request_id.clone(),
            attempt: self.outcome.attempt,
            index: self.index,
            body,
            phase,
        });
        self.index += 1;
    }

    fn phases(&mut self, text: &[u8], waiting: &mut Waiting) -> Vec<Phase> {
        let BodyRead::Events(parser) = &mut self.read else {
            return Vec::new();
        };
        parser.feed(text);
        self.parsed(waiting)
    }

    /// The phases of the complete events the parser holds.
    fn parsed(&mut self, waiting: &mut Waiting) -> Vec<Phase> {
        let mut phases = Vec::new();
        loop {
            let event = match &mut self.read {
                BodyRead::Events(parser) => parser.next_event(),
                BodyRead::Json { .. } | BodyRead::Rejection(_) | BodyRead::Unread => None,
            };
            let Some(event) = event else {
                break;
            };
            phases.extend(self.phase_of(&event, waiting));
        }
        phases
    }

    fn phase_of(&mut self, event: &SseEvent, waiting: &mut Waiting) -> Option<Phase> {
        match event.name.as_deref() {
            Some(b"message_start") => {
                let answer =
                    answer_from_json(&event.data, &["message"], self.outcome.diagnostics_named);
                self.usage.merge(&answer.usage);
                self.response.merge(&answer.response);
                if let Some(id) = answer.message_id {
                    self.saw_message_id(id);
                }
                Some(Phase::MessageStart {
                    usage: answer.usage,
                })
            }
            Some(b"content_block_delta") => {
                if self.first_content_at.is_none() {
                    self.first_content_at = Some((self.clock)());
                    return Some(Phase::FirstContentDelta);
                }
                if !self.saw_tool_use && is_tool_use_delta(&event.data) {
                    self.saw_tool_use = true;
                    return Some(Phase::ToolUseDelta);
                }
                None
            }
            Some(b"message_delta") => {
                let answer = answer_from_json(&event.data, &[], self.outcome.diagnostics_named);
                self.usage.merge(&answer.usage);
                self.response.merge(&answer.response);
                self.record_credit(&answer);
                Some(Phase::MessageDelta {
                    usage: answer.usage,
                })
            }
            Some(b"message_stop") => {
                self.saw_stop = true;
                Some(Phase::MessageStop)
            }
            // Read before the piece that carries it goes out, so a late rate limit is acted on no later than the
            // client sees it; the bytes the client sees are untouched.
            Some(b"error") => {
                self.stream_error.get_or_insert_with(|| {
                    crate::classify::filed_error_type(&event.data).unwrap_or_else(|| "error".into())
                });
                if let Some(on_error) = self.committed.on_error.take() {
                    on_error(event.data.clone(), waiting);
                }
                None
            }
            _ => None,
        }
    }

    /// Records a refusal's fallback credit token under the serving account. A stream's delta is recorded here, before
    /// the piece that carries it reaches the client, so a fallback the client sends while the upstream body is still
    /// open finds the issuer.
    fn record_credit(&self, answer: &Answer) {
        if answer.response.stop_reason.as_deref() != Some("refusal") {
            return;
        }
        if let Some(digest) = answer.credit_digest {
            self.credits.record(
                digest,
                &self.outcome.account_id,
                self.incarnation,
                (self.clock)(),
            );
        }
    }

    /// The answer's end reports go through `waiting`, ahead of the completion. Answers whether the usage went out.
    async fn finish(mut self, end: &BodyEnd, waiting: &mut Waiting) -> bool {
        let status = self.outcome.upstream_status;
        let (last, (skipped, largest), answer) = match &mut self.read {
            BodyRead::Events(parser) => {
                // A stream cut off after its last event never sent the empty line that would close it, so the
                // event, an error among them, can still be sitting in the parser.
                let last = parser.finish();
                // Read after `finish`, which counts an event the stream ended inside while it was being discarded.
                (last, parser.skipped(), None)
            }
            // Taken, so a copy up to `bound` is freed before the session memory's writes and the completion are
            // awaited.
            BodyRead::Json { body, .. } => (
                None,
                (0, 0),
                Some(answer_from_json(
                    &std::mem::take(body),
                    &[],
                    self.outcome.diagnostics_named,
                )),
            ),
            BodyRead::Rejection(_) | BodyRead::Unread => (None, (0, 0), None),
        };
        if let Some(event) = last {
            if let Some(phase) = self.phase_of(&event, waiting) {
                self.emit(Bytes::new(), Some(phase));
            }
        }
        if skipped > 0 {
            tracing::warn!(
                request_id = %self.trace.request_id,
                skipped,
                largest_bytes = largest,
                bound = INSPECT_BUFFER,
                "stream events past the parser's bound were skipped"
            );
        }
        if let Some(answer) = answer {
            self.usage.merge(&answer.usage);
            self.response.merge(&answer.response);
            // A JSON answer is whole only at the body's end.
            self.record_credit(&answer);
            if let Some(id) = answer.message_id {
                self.saw_message_id(id);
            }
        }
        // The API answering under another snapshot is the alias moving; one refresh brings the listing up to it.
        // A body that failed or was canceled may have named a model from a partial or misleading answer.
        if matches!(end, BodyEnd::Complete) {
            if let (Some(resolved), Some(served)) = (
                self.outcome.canonical_model.as_deref(),
                self.response.model.as_deref(),
            ) {
                self.catalog
                    .note_served(&self.outcome.account_id, resolved, served);
            }
        }
        self.fire_pending_hook().await;
        // Read off the end and the status, not off the copy, since a body past the read's bound is whole too.
        if matches!(end, BodyEnd::Complete)
            && (200..300).contains(&status)
            && !matches!(self.read, BodyRead::Events(_))
        {
            self.fire_whole().await;
        }
        // `incomplete` is a 200 whose message ended short: a cut, a stall, or a clean end before which a live
        // parser saw no stop and no error, which a success count would hide. A body read for no events proves nothing
        // and keeps the head's word. Any other status answered no message to cut short, so it stays `failed`, and a
        // cut or a stall still names its cause.
        let committed = status == 200;
        let stream_error = self.stream_error.take();
        // The error's own words for a body the upstream or the account's cancel ended short. A stream that carried an
        // `error` event ended in the upstream's own words, which its code already names.
        let words = match (end, &stream_error) {
            (BodyEnd::Canceled, _) => Some(canceled().to_string()),
            (BodyEnd::Failed { text, .. }, None) => Some(text.clone()),
            _ => None,
        };
        let outcome = match (end, stream_error) {
            (BodyEnd::Complete, None)
                if committed && matches!(self.read, BodyRead::Events(_)) && !self.saw_stop =>
            {
                Some((Outcome::Incomplete, STREAM_INCOMPLETE.into()))
            }
            (BodyEnd::Complete, None) => None,
            (BodyEnd::Complete, Some(error)) => Some((Outcome::Failed, error)),
            (BodyEnd::Canceled, _) => Some((Outcome::Canceled, ACCOUNT_CANCELED_CODE.into())),
            (BodyEnd::ClientGone, _) => Some((
                Outcome::Canceled,
                cut_code(self.trace.shutdown_mark.as_ref()).into(),
            )),
            (BodyEnd::Failed { .. }, Some(error)) => Some((Outcome::Failed, error)),
            (BodyEnd::Failed { cut, .. }, None) if committed => {
                Some((Outcome::Incomplete, cut.code().into()))
            }
            (BodyEnd::Failed { cut, .. }, None) => Some((Outcome::Failed, cut.code().into())),
        };
        let interruption = words
            .zip(outcome.as_ref().map(|(_, code)| code.clone()))
            .map(|(text, code)| Interruption {
                code,
                text,
                bytes_relayed: self.bytes,
            });
        if let Some(interruption) = &interruption {
            tracing::warn!(
                account = %self.outcome.account_id,
                request_id = %self.trace.request_id,
                upstream_request_id = self
                    .outcome
                    .upstream_request_id
                    .as_deref()
                    .map(tracing::field::display),
                bytes_relayed = interruption.bytes_relayed,
                code = %interruption.code,
                error = %interruption.text,
                "the upstream body ended short after the head"
            );
        }
        let ttfc_ms = self
            .first_content_at
            .map(|at| at - self.outcome.received_at);
        let usage = Some(std::mem::take(&mut self.usage)).filter(|usage| !usage.is_empty());
        if let Some(renewal) = self.committed.renewal.take() {
            renewal.send(
                (self.clock)(),
                status,
                usage.as_ref(),
                &self.response,
                outcome.is_none(),
                waiting,
            );
        }
        let usage_sent = match self.committed.affinity.take() {
            Some(affinity) => affinity.send(
                (self.clock)(),
                usage.as_ref(),
                &self.response,
                self.message_id.clone(),
                waiting,
            ),
            None => false,
        };
        // An event stream keeps no copy: its `error` event names the type under the override above.
        let copy = match &self.read {
            BodyRead::Rejection(body) => Some(body.as_slice()),
            BodyRead::Events(_) | BodyRead::Json { .. } | BodyRead::Unread => None,
        };
        let upstream = upstream_code(status, copy);
        self.trace
            .complete(
                &self.outcome,
                status,
                Completion {
                    end: outcome,
                    interruption,
                    message_id: self.message_id,
                    response: self.response,
                    response_bytes: Some(self.bytes),
                    response_chunks: Some(self.index),
                    skipped_events: skipped,
                    ttfc_ms,
                    upstream,
                    usage,
                },
            )
            .await;
        usage_sent
    }

    /// The id is handed off once, on first sight: `message_start` names it for a stream, the whole document for a
    /// JSON answer, and neither arrives twice. `chunk` and `finish` await its write once `phase_of` returns.
    fn saw_message_id(&mut self, id: String) {
        self.message_id.get_or_insert(id);
    }

    /// Awaited from `chunk`, `prefix` and `finish` once `phase_of` has had its turn, so an id and a stream's stop from
    /// each path reach the session memory the same way.
    async fn fire_pending_hook(&mut self) {
        if let (Some(id), Some(memory)) = (&self.message_id, &mut self.committed.memory) {
            memory.message_id(id).await;
        }
        if self.saw_stop && self.stream_error.is_none() {
            self.fire_whole().await;
        }
    }

    async fn fire_whole(&mut self) {
        if let Some(memory) = &mut self.committed.memory {
            memory.whole().await;
        }
    }
}

/// The measured pool a relayed connection came from, so the body task can hand it back.
#[derive(Clone)]
pub(crate) struct Checkin {
    pub pool: Arc<Pool>,
    pub key: PoolKey,
}

impl Checkin {
    /// Hands the connection back where the reader gives it up, and otherwise drops it, which closes it.
    pub(crate) fn put(self, reader: BodyReader<Conn>) {
        if let Some(conn) = reader.into_inner() {
            self.pool.checkin(self.key, conn);
        }
    }
}

/// Everything the body task needs once the head has been forwarded.
pub(crate) struct Relayed {
    /// Canceled when the account this body belongs to is disconnected or deleted.
    pub cancel: CancellationToken,
    /// The pool a cleanly ended body hands its connection back to, `None` where the connection closes with the body.
    pub checkin: Option<Checkin>,
    pub decoder: Option<Decoder>,
    /// The response's in-flight counts, released when this body ends.
    pub guards: Guards,
    pub idle_timeout: Duration,
    /// Body bytes already read, which go out ahead of anything the reader still produces.
    pub prefix: Bytes,
    pub publish: Publish,
    pub reader: BodyReader<Conn>,
}

/// Relays the upstream body as it arrives: one task reads, the response body drains the channel, and the
/// connection goes back to the pool only after a clean end. Spawned under `tracker` rather than bare, so a
/// shutdown can wait for a task a cut connection left running.
pub(crate) fn relay_body(relayed: Relayed, tracker: &TaskTracker) -> Body {
    let (tx, rx) = mpsc::channel::<Result<Bytes, TransportError>>(CHANNEL_DEPTH);
    // The head carries no length, so a clean end behind a piece the client never took would pass a cut answer off as
    // a whole one. A full channel has no room for the error, so it goes out through this slot.
    let untaken = Arc::new(Mutex::new(None));
    let left = untaken.clone();
    tracker.spawn(async move {
        let Relayed {
            cancel,
            checkin,
            mut decoder,
            mut guards,
            idle_timeout,
            prefix,
            mut publish,
            mut reader,
        } = relayed;
        let down = Downstream {
            tx,
            cancel,
            idle_timeout,
            untaken,
        };
        let mut waiting = Waiting::default();
        let end = 'body: {
            if !prefix.is_empty() {
                let piece = match decode_piece(decoder.as_mut(), prefix) {
                    Ok(piece) => piece,
                    Err(error) => break 'body down.failed(error).await,
                };
                publish.prefix(&piece, &mut waiting).await;
                if let Some(end) = down.send(Ok(piece)).await {
                    break 'body end;
                }
            }
            loop {
                // A caller that hangs up mid-stream has to release the upstream connection right away; waiting
                // for the next chunk would hold it until the idle timeout on a stream that has gone quiet.
                let read = tokio::select! {
                    _ = down.tx.closed() => break 'body BodyEnd::ClientGone,
                    // The credential this stream was opened with is gone, so the body ends in an error and
                    // axum closes the caller's connection rather than letting a dead account keep streaming.
                    _ = down.cancel.cancelled() => break 'body BodyEnd::Canceled,
                    read = tokio::time::timeout(idle_timeout, reader.next_chunk()) => read,
                };
                let next = match read {
                    Err(_) => break 'body down.failed(TransportError::Stalled(idle_timeout)).await,
                    Ok(Err(error)) => break 'body down.failed(error).await,
                    Ok(Ok(next)) => next,
                };
                let Some(chunk) = next else {
                    break;
                };
                let piece = match decode_piece(decoder.as_mut(), chunk) {
                    Ok(piece) => piece,
                    Err(error) => {
                        break 'body down.failed(error).await;
                    }
                };
                // Published before the piece goes out, so a late rate-limit error is acted on no later than the
                // client sees it. That holds while the router's mailbox has room; a full one makes the cooldown
                // wait until after the body's end, behind the client's answer.
                publish.chunk(&piece, &mut waiting).await;
                if piece.is_empty() {
                    continue;
                }
                if let Some(end) = down.send(Ok(piece)).await {
                    break 'body end;
                }
            }
            if let Some(mut decoder) = decoder {
                match decoder.finish_bounded(STREAM_DECODED_CHUNK_MAX) {
                    Ok(tail) if !tail.is_empty() => {
                        let tail = Bytes::from(tail);
                        // The tail is the rest of the decoded body, so the chunks a consumer joins are the
                        // whole of what the caller received.
                        publish.chunk(&tail, &mut waiting).await;
                        if let Some(end) = down.send(Ok(tail)).await {
                            break 'body end;
                        }
                    }
                    Err(error) => {
                        break 'body down.failed(error).await;
                    }
                    Ok(_) => {}
                }
            }
            BodyEnd::Complete
        };
        match end {
            BodyEnd::Canceled => {
                // The upstream socket goes first. A caller that stopped reading leaves the channel full, so
                // waiting for capacity to report the end would keep a dead account's connection open for as
                // long as that caller cares to hold it.
                drop(reader);
                let _ = down.tx.try_send(Err(canceled()));
            }
            BodyEnd::ClientGone | BodyEnd::Failed { .. } => {}
            // Checking in before the sender drops is what makes the connection available again by the time the
            // caller sees the end of the body, which is the only ordering a sequential caller can observe.
            BodyEnd::Complete => {
                if let Some(checkin) = checkin {
                    checkin.put(reader);
                }
            }
        }
        let usage_sent = publish.finish(&end, &mut waiting).await;
        // A committed usage releases the request's booking itself. Any other end names the cause of the end report
        // the guards send when they drop below: a body that ran to its end without a usage is an answer the
        // upstream refused, a cut or a stall is the transport's, and a caller or an account that left is a cancel.
        guards.ended(if usage_sent {
            None
        } else {
            Some(match end {
                BodyEnd::Complete => REFUSED,
                BodyEnd::Failed { .. } => TRANSPORT_ERROR,
                BodyEnd::Canceled | BodyEnd::ClientGone => CANCELED,
            })
        });
        if waiting.is_empty() {
            // Ahead of the sender's drop, so a caller that has read the body's end finds the account's count
            // released.
            drop(guards);
            drop(down);
        } else {
            // The client reads its EOF before any report is awaited: a full mailbox holds the account ticket, never
            // the answer. The count is released once the reports are queued, so under a wedged loop a client's next
            // turn can arrive before this one's affinity number is filed, and its climb runs without the wait.
            drop(down);
            waiting.land().await;
            drop(guards);
        }
    });
    Body::from_stream(futures::stream::unfold(
        (rx, left),
        |(mut rx, left)| async move {
            let item = match rx.recv().await {
                Some(item) => item,
                None => Err(left.lock().expect("no holder panics").take()?),
            };
            Some((item, (rx, left)))
        },
    ))
}

/// How the relayed body stopped, which decides what happens to the upstream connection.
enum BodyEnd {
    Canceled,
    /// The caller is no longer listening, or took no piece for the idle time.
    ClientGone,
    Complete,
    /// The body ended in an error the caller has already been sent. `cut` is the cause the completion names and
    /// `text` the error's own words, which the warning and the event carry.
    Failed {
        cut: Cut,
        text: String,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Cut {
    Stalled,
    Transport,
    Undecodable,
}

impl Cut {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Cut::Stalled => STREAM_STALLED,
            Cut::Transport => STREAM_CUT,
            Cut::Undecodable => STREAM_UNDECODABLE,
        }
    }

    /// The relay's own 502 for a response it could not read after the head.
    pub(crate) fn failure(self) -> Failure {
        match self {
            Cut::Stalled => UPSTREAM_STALLED,
            Cut::Transport => UPSTREAM_CUT,
            Cut::Undecodable => UPSTREAM_UNDECODABLE,
        }
    }

    /// The idle bound's stall, a decoder's refusal of the payload, and a cut for anything else, the per-chunk bound
    /// among them, so a streamed body and a buffered one file each error alike.
    pub(crate) fn of(error: &TransportError) -> Cut {
        match error {
            TransportError::Stalled(_) => Cut::Stalled,
            TransportError::Decode(_) => Cut::Undecodable,
            _ => Cut::Transport,
        }
    }
}

/// The caller's side of a relayed body.
struct Downstream {
    tx: mpsc::Sender<Result<Bytes, TransportError>>,
    cancel: CancellationToken,
    idle_timeout: Duration,
    /// The error that the body yields behind the pieces still in the channel, filled ahead of the sender's drop.
    untaken: Arc<Mutex<Option<TransportError>>>,
}

impl Downstream {
    /// One piece downstream, raced against cancellation, answering how the body ends when the piece did not go out.
    /// Without the race a caller that stops reading with the channel full would pin this task inside `send` and, with
    /// it, the upstream connection: cancellation could not be observed until the caller resumed or hung up. A receiver
    /// that is gone resolves the send on its own. A caller that stays connected and takes nothing, a suspended process
    /// for one, is given `idle_timeout` for each piece and then counts as gone.
    async fn send(&self, item: Result<Bytes, TransportError>) -> Option<BodyEnd> {
        let sent = until_canceled(self.tx.send(item), &self.cancel);
        match tokio::time::timeout(self.idle_timeout, sent).await {
            Ok(None) => Some(BodyEnd::Canceled),
            Ok(Some(Ok(()))) => None,
            Ok(Some(Err(_))) => Some(BodyEnd::ClientGone),
            Err(_) => {
                *self.untaken.lock().expect("no holder panics") = Some(not_taken());
                Some(BodyEnd::ClientGone)
            }
        }
    }

    /// A failure goes to the caller as the body's last item, and the end names its cause and its words.
    async fn failed(&self, error: TransportError) -> BodyEnd {
        let cut = Cut::of(&error);
        let text = error.to_string();
        let _ = self.send(Err(error)).await;
        BodyEnd::Failed { cut, text }
    }
}

/// What came of reading a body the relay has to look at before it can decide what to do with it.
pub(crate) enum Drained {
    /// The whole body, read within the bound.
    Complete(Bytes),
    /// The bound was passed. These bytes still belong to the caller and go out ahead of the rest of the body,
    /// which the reader is still holding.
    TooLarge(Bytes),
}

/// Reads a response body into memory until it ends or outgrows the bound. The reader stays with the caller either way:
/// after a clean end it hands back the connection where no byte stands behind the body and the head lets it be kept,
/// and after an overrun it is the only thing that can produce the rest of the body, whatever framing the upstream
/// chose.
pub(crate) async fn drain_bounded<C: AsyncRead + Unpin>(
    reader: &mut BodyReader<C>,
    idle_timeout: Duration,
) -> Result<Drained, TransportError> {
    let mut out = BytesMut::new();
    loop {
        let next = tokio::time::timeout(idle_timeout, reader.next_chunk())
            .await
            .map_err(|_| TransportError::Stalled(idle_timeout))??;
        let Some(chunk) = next else {
            return Ok(Drained::Complete(out.freeze()));
        };
        out.extend_from_slice(&chunk);
        if out.len() > MAX_BUFFERED_BODY {
            return Ok(Drained::TooLarge(out.freeze()));
        }
    }
}

fn decode_piece(decoder: Option<&mut Decoder>, raw: Bytes) -> Result<Bytes, TransportError> {
    match decoder {
        None => Ok(raw),
        Some(decoder) => decoder
            .feed_bounded(&raw, STREAM_DECODED_CHUNK_MAX)
            .map(Bytes::from),
    }
}

fn not_taken() -> TransportError {
    TransportError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "the client took no byte within the idle timeout",
    ))
}

fn canceled() -> TransportError {
    TransportError::Io(io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "the bound account was disconnected",
    ))
}
