//! The owned, serializable events the relay publishes. Nothing here borrows from the relay, so a consumer can
//! keep an event for as long as it likes without holding a request open.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Client,
    Keepalive,
}

impl Origin {
    pub fn as_str(self) -> &'static str {
        match self {
            Origin::Client => "client",
            Origin::Keepalive => "keepalive",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    CountTokens,
    Inference,
    Probe,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::CountTokens => "count_tokens",
            Kind::Inference => "inference",
            Kind::Probe => "probe",
        }
    }
}

/// What a request had to do with auto mode. Admission reads `Server` from the `safeguards` member, and the ledger
/// reads `BodyShape` off a `body_shape` refusal before any dispatch, whatever admission read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoMode {
    BodyShape,
    Server,
}

impl AutoMode {
    pub fn as_str(self) -> &'static str {
        match self {
            AutoMode::BodyShape => "body_shape",
            AutoMode::Server => "server",
        }
    }
}

/// The client's own auto-mode classifier call, marked by the class header `auxiliary` with the beta
/// `auto-mode-classifier-2026-07-16` under the Claude Code client class. One word per standing, so the row and the
/// console spell it alike.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Classifier {
    /// The marked call, which takes no share of a plan window on the account its judged turn ended on.
    Client,
    /// A classifier call whose committed attempt ran off the account and incarnation the judged turn's stream ended
    /// on, or in a session with no turn to judge: the upstream charges it as any call.
    ClientOff,
}

impl Classifier {
    pub fn as_str(self) -> &'static str {
        match self {
            Classifier::Client => "client",
            Classifier::ClientOff => "client_off",
        }
    }
}

/// Who put a diagnostics feature on the request the upstream answered, the client or the relay: the
/// `diagnostics.previous_message_id` member under the pool's `cache_diagnostics` switch, and the thinking-binding beta
/// under its `thinking_diagnostics` switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiagnosticsSource {
    Client,
    Router,
}

impl DiagnosticsSource {
    pub fn as_str(self) -> &'static str {
        match self {
            DiagnosticsSource::Client => "client",
            DiagnosticsSource::Router => "router",
        }
    }
}

/// The relay's error code for a body refused for its shape. The ledger matches a completion's code against it to
/// record the `BodyShape` standing, so both crates read the one spelling rather than each writing its own.
pub const BODY_SHAPE_ERROR_CODE: &str = "body_shape";

/// Token counts as the upstream reported them. A field the upstream did not send stays `None`, never zero,
/// so a missing usage block is told apart from an empty one.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_5m_tokens: Option<u64>,
    pub cache_write_1h_tokens: Option<u64>,
    /// `output_tokens_details.thinking_tokens`: the share of `output_tokens` spent thinking, never more than it.
    pub thinking_tokens: Option<u64>,
    /// `server_tool_use.web_search_requests` and `web_fetch_requests`: calls, not tokens.
    pub web_search_requests: Option<u64>,
    pub web_fetch_requests: Option<u64>,
    pub service_tier: Option<String>,
    pub cache_miss_reason: Option<String>,
    /// The answer's turns that an advisor's model served, in the order of `usage.iterations`. Empty for an answer
    /// that lists none.
    pub advisor_iterations: Vec<AdvisorIteration>,
}

/// One entry of the type `advisor_message` in an answer's `usage.iterations`: a turn that the advisor's model served
/// inside the answer. No top-level member of the usage block holds its counts.
#[derive(Clone, Debug, PartialEq)]
pub struct AdvisorIteration {
    /// The entry's place in the list, counted from 0 over each entry of the list.
    pub place: u32,
    /// The model as the entry names it.
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_5m_tokens: u64,
    pub cache_write_1h_tokens: u64,
}

impl Usage {
    /// `message_delta` repeats the counts it knows with running values, so the later value replaces the
    /// earlier one field by field and a field only `message_start` carried survives. The write columns are
    /// the exception: a read that names the 5-minute column alone carries the bare total of the older wire
    /// shape, and a delta repeats that total for an answer whose start already gave the split, so the split
    /// stands or a 1-hour write would be counted a second time as a 5-minute one. A later read that lists advisor
    /// iterations replaces the earlier list whole, since one read carries the answer's whole list.
    pub fn merge(&mut self, later: &Usage) {
        overlay(&mut self.input_tokens, &later.input_tokens);
        overlay(&mut self.output_tokens, &later.output_tokens);
        overlay(&mut self.cache_read_tokens, &later.cache_read_tokens);
        let bare_total = later.cache_write_1h_tokens.is_none();
        if later.cache_write_5m_tokens.is_some()
            && !(bare_total && self.cache_write_1h_tokens.is_some())
        {
            self.cache_write_5m_tokens = later.cache_write_5m_tokens;
        }
        overlay(
            &mut self.cache_write_1h_tokens,
            &later.cache_write_1h_tokens,
        );
        overlay(&mut self.thinking_tokens, &later.thinking_tokens);
        overlay(&mut self.web_search_requests, &later.web_search_requests);
        overlay(&mut self.web_fetch_requests, &later.web_fetch_requests);
        overlay(&mut self.service_tier, &later.service_tier);
        overlay(&mut self.cache_miss_reason, &later.cache_miss_reason);
        if !later.advisor_iterations.is_empty() {
            self.advisor_iterations = later.advisor_iterations.clone();
        }
    }

    pub fn is_empty(&self) -> bool {
        *self == Usage::default()
    }
}

/// The blocks an answer dropped from the request under one `<type>.<reason>` key of its `input_transformations`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InputTransformation {
    pub blocks: u64,
    /// The lowest index `i` of the dropped blocks' `messages.{i}` paths.
    pub first_message: u64,
}

/// What the answer said about itself beyond its usage, read from `message_start` (the served model), from
/// `message_delta` (the stop, the context edits, the refusal), or from the whole JSON answer. A member the
/// upstream did not send stays `None`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResponseFacts {
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
    /// The `model` the answer names, as sent; the ledger records it only when it differs from the resolved one.
    pub model: Option<String>,
    pub speed: Option<String>,
    pub inference_geo: Option<String>,
    /// The sum of `context_management.applied_edits[].cleared_input_tokens`.
    pub cleared_input_tokens: Option<u64>,
    pub refusal_category: Option<String>,
    pub refusal_recommended_model: Option<String>,
    /// The SHA-256 of `stop_details.fallback_credit_token` where the answer carries one, which the upstream issues with
    /// a refusal, lowercase hex, `None` elsewhere.
    pub issued_digest: Option<String>,
    /// The blocks the answer dropped from the request, per `<type>.<reason>` key of `input_transformations`. An
    /// empty map for an answer that listed nothing, `None` for an answer without the member.
    pub input_transformations: Option<BTreeMap<String, InputTransformation>>,
}

impl ResponseFacts {
    /// A later read replaces an earlier one member by member, as `Usage::merge` does: `message_delta` names the
    /// stop that `message_start` could not, and neither unsays what the other already told.
    pub fn merge(&mut self, later: &ResponseFacts) {
        overlay(&mut self.stop_reason, &later.stop_reason);
        overlay(&mut self.stop_sequence, &later.stop_sequence);
        overlay(&mut self.model, &later.model);
        overlay(&mut self.speed, &later.speed);
        overlay(&mut self.inference_geo, &later.inference_geo);
        overlay(&mut self.cleared_input_tokens, &later.cleared_input_tokens);
        overlay(&mut self.refusal_category, &later.refusal_category);
        overlay(&mut self.issued_digest, &later.issued_digest);
        overlay(
            &mut self.refusal_recommended_model,
            &later.refusal_recommended_model,
        );
        overlay(
            &mut self.input_transformations,
            &later.input_transformations,
        );
    }

    pub fn is_empty(&self) -> bool {
        *self == ResponseFacts::default()
    }
}

/// The later-wins rule both merges apply member by member: a later value replaces the earlier one, and a member the
/// later read left out keeps what the earlier one said.
fn overlay<T: Clone>(earlier: &mut Option<T>, later: &Option<T>) {
    if later.is_some() {
        earlier.clone_from(later);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    FirstContentDelta,
    MessageDelta { usage: Usage },
    MessageStart { usage: Usage },
    MessageStop,
    ToolUseDelta,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    AuthFailed,
    Canceled,
    RateLimited,
    Succeeded,
    TransportError,
    UpstreamError,
}

impl AttemptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AttemptOutcome::AuthFailed => "auth_failed",
            AttemptOutcome::Canceled => "canceled",
            AttemptOutcome::RateLimited => "rate_limited",
            AttemptOutcome::Succeeded => "succeeded",
            AttemptOutcome::TransportError => "transport_error",
            AttemptOutcome::UpstreamError => "upstream_error",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Canceled,
    Exhausted,
    Failed,
    /// A 200 answer whose body ended before its end; the error code says how.
    Incomplete,
    Rejected,
    Succeeded,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Canceled => "canceled",
            Outcome::Exhausted => "exhausted",
            Outcome::Failed => "failed",
            Outcome::Incomplete => "incomplete",
            Outcome::Rejected => "rejected",
            Outcome::Succeeded => "succeeded",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CooldownSet {
    pub scope: String,
    pub until: i64,
    pub reason: String,
    pub window: String,
}

/// What the body said about the request, read once at observation from the parse the relay performs for the
/// restoration. Absent members stay `None`; the counts are 0 for a body with no such member.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RequestShape {
    /// The effort the upstream applies: the `output_config.effort` of the last `messages` entry with role
    /// `system` that carries one, else the top-level `output_config.effort`.
    pub effort: Option<String>,
    /// `thinking.type` and `thinking.budget_tokens`.
    pub thinking_type: Option<String>,
    pub thinking_budget: Option<u64>,
    pub max_tokens: Option<u64>,
    pub tool_count: u32,
    pub system_blocks: u32,
    pub message_count: u32,
    /// `context_management.edits[].type`, in the body's order.
    pub context_edits: Vec<String>,
    pub temperature: Option<f64>,
    pub speed: Option<String>,
    pub service_tier: Option<String>,
    /// The body carries a top-level `safeguards` member, read through escapes.
    pub safeguards: bool,
}

/// The class of a caller that is not Claude Code: a request's label is `claude-code/<entrypoint>` or `other`.
pub const OTHER_CLIENT: &str = "other";

/// Who sent the request and what its hint headers and its attribution line said about the turn, read once at
/// admission. Every member but `class` is absent unless the client sent it.
#[derive(Clone, Debug, PartialEq)]
pub struct ClientFacts {
    /// `claude-code/<entrypoint>` for a `claude-cli/` user agent, else `other`.
    pub class: String,
    /// `x-claude-code-agent-type`, on a subagent's own turns.
    pub agent_type: Option<String>,
    /// `Some(Classifier::Client)` for the client's own auto-mode classifier call, as the headers mark it at admission,
    /// before the router answers whether it runs on the judged turn's account (`RequestComplete::classifier`). `None`
    /// otherwise, and for every client outside the Claude Code class.
    pub classifier: Option<Classifier>,
    /// `x-claude-code-compaction`, on the summarization request.
    pub compaction: Option<String>,
    /// `x-claude-code-context-compacted`, once on the first request after a compaction.
    pub context_compacted: Option<String>,
    /// The sum of `x-claude-code-prev-tool-durations` in milliseconds; the per-tool list is not kept.
    pub prev_tool_ms: Option<i64>,
    /// `x-claude-code-request-class`.
    pub request_class: Option<String>,
    /// `cc_turn_origin` off the attribution line, first-party only; never restored, since the relay cannot
    /// know who started the turn.
    pub turn_origin: Option<String>,
}

impl Default for ClientFacts {
    fn default() -> Self {
        ClientFacts {
            class: OTHER_CLIENT.into(),
            agent_type: None,
            classifier: None,
            compaction: None,
            context_compacted: None,
            prev_tool_ms: None,
            request_class: None,
            turn_origin: None,
        }
    }
}

/// One guardrail that matched the request, at its position in the key's list, `blocked` on the first enforcing one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardrailMatch {
    pub id: String,
    pub position: u32,
    pub blocked: bool,
}

/// What the relay's fork detection read of the request: for one whose messages continue another conversation
/// of the key and generation at depth 2 or deeper, that conversation's root (its session id) and the matched
/// depth. Both `None` for a session's own continuation, a match at depth 1, an auxiliary request and a refusal
/// published before the climb ran.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Fork {
    pub forked_from: Option<String>,
    pub fork_depth: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct RequestObserved {
    pub request_id: String,
    pub origin: Origin,
    pub kind: Kind,
    pub key_id: Option<String>,
    /// The key's `created_at`, the generation every rollup row of this request is filed under; 0 with no key.
    pub key_generation: i64,
    pub pool_id: Option<String>,
    pub session_id: Option<String>,
    pub agent_id: Option<String>,
    pub parent_agent_id: Option<String>,
    pub instance_id: Option<String>,
    pub model: String,
    /// The name the router records the model under: the dated id the catalog lists once the router has
    /// resolved the client's spelling, the folded spelling (the `[1m]` suffix removed, ASCII lowercased) until
    /// then.
    pub canonical_model: String,
    /// The spelling the body carries upstream: the client's `model` minus the `[1m]` suffix, ASCII lowercased.
    pub wire_model: String,
    pub stream: bool,
    pub headers: Vec<(String, String)>,
    /// The body as received, where a reader keeps it: the key captures bodies, or the request is a client's inference,
    /// the key's pool warms caches and the key holds the permission. Empty otherwise, and for a refusal published
    /// before the body was read.
    pub body: Bytes,
    /// The length of the body as received, which a request's row counts whether or not the event carries the body.
    pub body_len: u64,
    /// The key's effective capture window; zero means the ledger keeps no bodies for this request.
    pub body_capture_hours: u32,
    /// Empty for a refusal published before the body was read.
    pub shape: RequestShape,
    /// The static chain's last boundary, lowercase hex; `None` without a chain.
    pub static_hash: Option<String>,
    /// Every message boundary, lowercase hex; empty without a chain.
    pub boundaries: Arc<[String]>,
    /// The positions in `boundaries` of the message boundaries the request marked with `cache_control`, ascending.
    pub marked: Arc<[usize]>,
    /// The class and hint facts read at admission, structured; `headers` carries the same hint headers
    /// unstructured, as the caller spelled them.
    pub client: ClientFacts,
    /// Decided at admission from the body's `safeguards` member, `None` for a request that did not ask for a
    /// server-side check and for a refusal published before the body was read. The ledger records a `body_shape`
    /// refusal before any dispatch as `BodyShape` whatever this says.
    pub auto_mode: Option<AutoMode>,
    /// What the fork detection read, both members `None` for a refusal published before the climb ran.
    pub fork: Fork,
    /// The caller presented the secret a rotation retired.
    pub presented_retired: bool,
    /// The key's `rotated_at` at authentication, `None` for a key never rotated: which rotation a retired
    /// presentation belongs to.
    pub rotation_at: Option<i64>,
    /// The guardrail that blocked the request, `None` where none did or none was evaluated.
    pub guardrail_id: Option<String>,
    /// Every guardrail that matched, in evaluation order, empty for a refusal published before the step.
    pub guardrails: Vec<GuardrailMatch>,
    pub received_at: i64,
    /// The SHA-256 of the body's top-level `fallback_credit_token`, lowercase hex, `None` without one. The token itself
    /// never leaves the relay's read.
    pub fallback_digest: Option<String>,
    /// The selection's `marker` fact: the body carries a `cache_control` marker, or the pool's TTL policy adds one.
    /// False for a refusal published before the body was read.
    pub cache_marker: bool,
}

#[derive(Clone, Debug)]
pub struct AccountSelected {
    pub request_id: String,
    pub attempt: u8,
    pub account_id: String,
    /// The incarnation of the account row that the attempt used.
    pub incarnation: u64,
    pub account_kind: String,
    /// The serving account's class at the attempt, the registry's `usage_based` flag as the selection read it.
    pub usage_based: bool,
    pub pin_epoch: Option<u64>,
    pub started_at: i64,
    /// The TTL the relay rewrote the body to on this attempt, in milliseconds; `None` when the body went as sent.
    pub cache_ttl_ms: Option<i64>,
    /// The `cc_prev_req` value that this pass's restoration wrote into the attribution line, `None` where it wrote
    /// none.
    pub prev_req: Option<String>,
    /// The selection trace as JSON, `None` for a probe's own placement.
    pub selection: Option<String>,
    /// The size of the session's previous request as the selection handed it on (`PreviousRow::input_tokens`).
    pub previous_input_tokens: Option<u64>,
    /// Whether the pin's cache entry was past its lifetime at the selection (`PreviousRow::entry_expired`).
    pub entry_expired: Option<bool>,
    /// Whether the pin carried `ended` when the routing task took the request (`PreviousRow::agent_released`).
    pub agent_released: Option<bool>,
    /// Whether the pin carried the keepalive's stop when the routing task took the request
    /// (`PreviousRow::keepalive_stopped`).
    pub keepalive_stopped: Option<bool>,
}

#[derive(Clone, Debug)]
pub struct ResponseHead {
    pub request_id: String,
    pub attempt: u8,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// The data of the committing event of a held stream: `message_start` or the `error` that failed it.
    pub first_event: Option<Bytes>,
    pub outcome: AttemptOutcome,
    pub cooldown: Option<CooldownSet>,
    /// When the request body was flushed to the upstream, so a waterfall can show the write phase.
    pub written_at: i64,
    pub observed_at: i64,
}

#[derive(Clone, Debug)]
pub struct ResponseChunk {
    pub request_id: String,
    pub attempt: u8,
    pub index: u32,
    /// The decoded inspection copy, so a consumer reads text whatever the wire coding was.
    pub body: Bytes,
    pub phase: Option<Phase>,
}

/// A body that ended short after the head: the code the request's `error_code` carries, the error's own words and
/// the bytes the caller received before the end.
#[derive(Clone, Debug, PartialEq)]
pub struct Interruption {
    pub code: String,
    pub text: String,
    pub bytes_relayed: u64,
}

#[derive(Clone, Debug)]
pub struct RequestComplete {
    pub request_id: String,
    /// The key and its pool as the observation named them, `None` for a refusal published before the key was read.
    /// The completion repeats them with the origin and the kind, so a subscriber that missed the observation still
    /// reads the outcome against them.
    pub key_id: Option<String>,
    pub pool_id: Option<String>,
    pub origin: Origin,
    pub kind: Kind,
    pub attempt: u8,
    pub account_id: Option<String>,
    pub outcome: Outcome,
    pub status: u16,
    pub usage: Option<Usage>,
    /// Empty for a local answer and for an upstream that named nothing.
    pub response: ResponseFacts,
    pub ttfb_ms: Option<i64>,
    pub ttfc_ms: Option<i64>,
    pub error_code: Option<String>,
    pub client_drift: Option<String>,
    /// The item or the header fault a `client_contract` refusal named, `None` for every other request.
    pub client_contract: Option<String>,
    pub client_version: Option<String>,
    pub response_bytes: Option<u64>,
    /// How many `ResponseChunk` events the relay published for this request; `None` for a local answer with
    /// no relayed body.
    pub response_chunks: Option<u32>,
    /// The holds the request waited through before its answer, as the `CohortHold` JSON the selection trace
    /// carries; `None` for a request never held. Set on a request held and then served, and on one whose hold
    /// ended in an exhaustion with no attempt dispatched.
    pub held: Option<String>,
    /// The source of the `diagnostics` member on the body the answering leg sent, `None` for a body without one:
    /// the gate refused it, the switch is off, a strip after a 400 removed it, the request is a token count, or
    /// no leg answered.
    pub diagnostics: Option<DiagnosticsSource>,
    /// The source of the thinking-binding beta on the answering leg's head, `None` where the head went without it:
    /// the gate refused it, the switch is off, a strip after a 400 removed it, or no leg answered. A token count
    /// reads `Client` where the caller sent the beta.
    pub thinking_diagnostics: Option<DiagnosticsSource>,
    /// The `id` of the message the committed answer carried (`message_start`, or the JSON document), as the
    /// upstream sent it; `None` for a local answer, a cut before the first event, or an answer without one.
    pub message_id: Option<String>,
    /// Events the stream's parser skipped for passing its bound, 0 where none was: the relay logs them and the
    /// ledger reads nothing of it.
    pub skipped_events: u32,
    /// `None` for a clean end, a client that left, a local answer, and a stream that carried an `error` event, whose
    /// code is the error's own type.
    pub interruption: Option<Interruption>,
    /// `Some(ClientOff)` for a classifier call the router answered off on the leg that answered the client, the drop
    /// guard's completion of a call cut once that leg answered among them. `None` for every other request, a marked
    /// call that ended before a leg answered among them, whether the relay ended it or the client left while a leg
    /// waited for its head. Neither a cut call nor one with no leg has counts to price. The landing writes it over the
    /// observation's word.
    pub classifier: Option<Classifier>,
    pub finished_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureOutcome {
    Canceled,
    Failed,
    Forwarded,
}

impl FeatureOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            FeatureOutcome::Canceled => "canceled",
            FeatureOutcome::Failed => "failed",
            FeatureOutcome::Forwarded => "forwarded",
        }
    }
}

/// How a feature endpoint request ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeatureEnd {
    /// The domain check, sent upstream without an account. It leaves no row.
    DomainCheck { outcome: FeatureOutcome },
    /// Refused by the router. It leaves no row.
    Refused {
        code: &'static str,
        /// `artifacts` or `connectors`, `None` on a 401, on a domain check and for a request that matched no row.
        feature: Option<&'static str>,
        /// `None` on a 401 and on a domain check.
        key_id: Option<String>,
    },
    /// Sent upstream under an account, the one end that leaves a row. `status` is the status that went back,
    /// `None` where no upstream head arrived, and `error_code` the router's code where it answered by itself.
    Sent {
        account_id: String,
        error_code: Option<&'static str>,
        /// `artifacts` or `connectors`.
        feature: &'static str,
        key_id: String,
        outcome: FeatureOutcome,
        status: Option<u16>,
    },
}

/// One feature endpoint request at its end.
#[derive(Clone, Debug)]
pub struct FeatureCall {
    pub duration_ms: u64,
    pub end: FeatureEnd,
    pub id: String,
    pub method: String,
    /// The path without its query.
    pub path: String,
    pub received_at: i64,
}

/// One queue carries every variant, so a subscriber sees a request's chunks between its head and its
/// completion and never has to reconcile two receivers.
// Boxing the completion would put an allocation on every clone the bus makes per subscriber, to shrink a
// value whose queues are already bounded.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub enum Event {
    AccountSelected(AccountSelected),
    FeatureCall(FeatureCall),
    RequestComplete(RequestComplete),
    RequestObserved(RequestObserved),
    ResponseChunk(ResponseChunk),
    ResponseHead(ResponseHead),
}

impl Event {
    pub fn request_id(&self) -> &str {
        match self {
            Event::AccountSelected(e) => &e.request_id,
            Event::FeatureCall(e) => &e.id,
            Event::RequestComplete(e) => &e.request_id,
            Event::RequestObserved(e) => &e.request_id,
            Event::ResponseChunk(e) => &e.request_id,
            Event::ResponseHead(e) => &e.request_id,
        }
    }
}

/// The header that carries the router's marker of the client process's instance.
pub const INSTANCE_ID_HEADER: &str = "x-phoebis-instance-id";

/// Caller headers the relay never repeats upstream: the hop-by-hop ones describe the caller's connection
/// rather than the payload, cookies and proxy credentials are the caller's own secrets, forwarding headers
/// would disclose the caller's network, and `x-phoebis-instance-id` is the router's marker of the client process's
/// instance. The credential, `anthropic-beta`, `connection`, `content-encoding`, `content-length`, and `host` are not
/// here because the relay owns their values rather than dropping them, as the match in its `outbound_headers` shows.
pub const NEVER_COPIED: &[&str] = &[
    "cookie",
    // A caller's `Expect: 100-continue` would make the upstream wait for a continue the relay never sends, since
    // the body is written at once.
    "expect",
    "forwarded",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "via",
    "x-forwarded-for",
    "x-forwarded-host",
    "x-forwarded-port",
    "x-forwarded-proto",
    "x-forwarded-server",
    INSTANCE_ID_HEADER,
    "x-real-ip",
];

/// Request headers no consumer may see beyond `NEVER_COPIED`: the credentials, and the framing headers the relay
/// regenerates for its own hop. `header_published` refuses a name either list holds, mirroring the relay's outbound
/// rule so that what keepalive replays is what the caller sent.
///
/// `accept-encoding` is the one entry that is neither: a probe asks for an identity answer so its usage parser reads
/// the body without a decode, and the probe's bytes toward the upstream stay as the recorded fixtures pin them.
const HEADER_DENYLIST: &[&str] = &[
    "accept-encoding",
    "authorization",
    "connection",
    "content-length",
    "host",
    "x-api-key",
];

/// Everything the two lists do not name travels, so a header the client starts sending after this code was
/// written still reaches a replay as the caller spelled it.
pub fn header_published(name: &str) -> bool {
    !NEVER_COPIED
        .iter()
        .chain(HEADER_DENYLIST)
        .any(|denied| denied.eq_ignore_ascii_case(name))
}

/// Bound on the `User-Agent` a ledger row keeps, the same as the identity fields carry: the header reaches the
/// row from a request refused before any key was read, so it is the one string an unauthenticated caller can put
/// there.
pub const USER_AGENT_MAX_BYTES: usize = 256;

/// `value` cut to `USER_AGENT_MAX_BYTES` at a character boundary: the one rule the row and the live step apply.
pub fn user_agent_cut(value: &str) -> &str {
    &value[..value.floor_char_boundary(USER_AGENT_MAX_BYTES)]
}

pub fn user_agent_of(headers: &[(String, String)]) -> Option<String> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
        .map(|(_, v)| v)?;
    Some(user_agent_cut(value).to_string())
}

/// The name of a request that sent no client version.
const UNKNOWN_VERSION: &str = "unknown";

/// The one subject of each client version that does not read as a release.
pub const OTHER_VERSION: &str = "other";

const RELEASE_VERSION_MAX_BYTES: usize = 32;

/// The subject that a client version files under: the version itself where it reads as a release (one to four runs of
/// ASCII digits joined by single dots, at most 32 bytes), `other` for any other text and `unknown` for a request that
/// sent none. The version is the caller's own user agent, so each record and each metric series that is keyed by it
/// takes this subject, which holds each label to at most 32 bytes of digits and dots and files every other text under
/// one subject.
pub fn version_subject(version: Option<&str>) -> &str {
    match version {
        None => UNKNOWN_VERSION,
        Some(v)
            if v.len() <= RELEASE_VERSION_MAX_BYTES
                && v.split('.').count() <= 4
                && v.split('.')
                    .all(|run| !run.is_empty() && run.bytes().all(|b| b.is_ascii_digit())) =>
        {
            v
        }
        Some(_) => OTHER_VERSION,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_later_usage_carries_the_thinking_and_server_tool_counts_over_an_earlier_one() {
        let mut usage = Usage {
            output_tokens: Some(10),
            thinking_tokens: Some(4),
            web_search_requests: Some(1),
            ..Default::default()
        };
        usage.merge(&Usage {
            output_tokens: Some(40),
            thinking_tokens: Some(25),
            web_fetch_requests: Some(2),
            ..Default::default()
        });
        assert_eq!(
            (
                usage.output_tokens,
                usage.thinking_tokens,
                usage.web_search_requests,
                usage.web_fetch_requests
            ),
            (Some(40), Some(25), Some(1), Some(2)),
            "the later count wins and one only the earlier read carried survives"
        );
    }

    #[test]
    fn a_later_bare_write_total_does_not_replace_an_earlier_split() {
        // A streamed answer written at the 1-hour tier: `message_start` names the split, the final
        // `message_delta` repeats the write as one total with no tier.
        let mut usage = Usage {
            cache_write_5m_tokens: Some(0),
            cache_write_1h_tokens: Some(11_285),
            ..Default::default()
        };
        usage.merge(&Usage {
            cache_write_5m_tokens: Some(11_285),
            output_tokens: Some(90),
            ..Default::default()
        });
        assert_eq!(
            (
                usage.cache_write_5m_tokens,
                usage.cache_write_1h_tokens,
                usage.output_tokens
            ),
            (Some(0), Some(11_285), Some(90)),
            "the split stands and the counts beside it still move"
        );
        // With no split before it, a bare total is the whole write and the later one replaces the earlier.
        let mut bare = Usage {
            cache_write_5m_tokens: Some(3),
            ..Default::default()
        };
        bare.merge(&Usage {
            cache_write_5m_tokens: Some(5),
            ..Default::default()
        });
        assert_eq!(
            (bare.cache_write_5m_tokens, bare.cache_write_1h_tokens),
            (Some(5), None)
        );
    }

    #[test]
    fn the_answers_facts_merge_member_by_member_and_a_default_says_nothing() {
        let mut facts = ResponseFacts {
            model: Some("claude-opus-5".into()),
            speed: Some("fast".into()),
            ..Default::default()
        };
        facts.merge(&ResponseFacts {
            speed: Some("standard".into()),
            stop_reason: Some("refusal".into()),
            cleared_input_tokens: Some(1_200),
            ..Default::default()
        });
        assert_eq!(
            (
                facts.model.as_deref(),
                facts.speed.as_deref(),
                facts.stop_reason.as_deref(),
                facts.cleared_input_tokens
            ),
            (
                Some("claude-opus-5"),
                Some("standard"),
                Some("refusal"),
                Some(1_200)
            ),
            "a member only the earlier read carried survives the later one"
        );
        assert!(!facts.is_empty());
        assert!(ResponseFacts::default().is_empty());
    }

    #[test]
    fn a_user_agent_past_the_bound_is_cut_at_a_char_boundary() {
        // "é" is two bytes; landing the cut mid-character would produce invalid UTF-8.
        let long = format!("{}é{}", "a".repeat(255), "b".repeat(44));
        let headers = vec![("User-Agent".to_string(), long)];
        let cut = user_agent_of(&headers).unwrap();
        assert!(cut.len() <= USER_AGENT_MAX_BYTES);
        assert_eq!(cut, "a".repeat(255));
        assert!(user_agent_of(&[]).is_none());
    }

    #[test]
    fn user_agent_cut_on_a_value_under_at_and_over_the_bound_and_on_a_multibyte_boundary() {
        let under = "a".repeat(USER_AGENT_MAX_BYTES - 1);
        let at = "a".repeat(USER_AGENT_MAX_BYTES);
        assert_eq!(user_agent_cut(&under), under);
        assert_eq!(user_agent_cut(&at), at);
        assert_eq!(user_agent_cut(&format!("{at}b")), at);
        // "é" is two bytes and starts at the last byte the bound keeps, so the cut lands before it.
        assert_eq!(user_agent_cut(&format!("{under}é")), under);
    }
}
