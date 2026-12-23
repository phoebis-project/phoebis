//! The bus side of a request: the events that a request publishes and the guard that completes a request whose
//! handler was cut.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use bytes::Bytes;
use futures::future::{BoxFuture, Shared};
use futures::FutureExt;
use phoebis_bus::{
    AccountSelected, AttemptOutcome, AutoMode, Bus, Classifier, ClientFacts, CooldownSet, Event,
    Fork, GuardrailMatch, Interruption, Kind, Origin, Outcome, RequestComplete, RequestObserved,
    RequestShape, ResponseChunk, ResponseFacts, ResponseHead as BusHead, Usage,
};
use phoebis_oauth::Clock;
use phoebis_routing::{cohort_hold, ClientClass, CohortHold, HoldFacts, JudgedCharge, Selection};
use phoebis_store::ApiKeyRow;
use phoebis_transport::response::ResponseHead;
use tokio_util::task::TaskTracker;

use super::{cut_code, RelayOutcome, ShutdownMark};
use crate::chains::Chains;
use crate::credit::{hex_of, CreditDigest};
use crate::facts::{BodyFacts, ClientHints};
use crate::identity::{client_of, RequestIdentity};
use crate::observe::{close_miss_reason, published_headers};

const COMPLETION_POISONED: &str = "completion lock poisoned";

const LAST_FACT_POISONED: &str = "last fact lock poisoned";

/// The end of a fact's task, which each waiter clones: the caller of `Trace::hand_fact`, the handler or the stream
/// body's task, awaits it, and so does the task of the completion that the guard's drop publishes. A task that ended in
/// a panic reads as ended.
pub(crate) type FactLanded = Shared<BoxFuture<'static, ()>>;

/// The bus-facing side of one request: the identity every event of the request carries, and the instant the
/// timeline is measured from. Every method is a no-op without a bus.
#[derive(Clone)]
pub(crate) struct Trace {
    pub(super) bus: Option<Bus>,
    pub request_id: String,
    pub received_at: i64,
    pub(super) kind: Kind,
    pub(super) probe_generation: Option<i64>,
    /// The holds waited through so far. Kept here rather than threaded to each outcome, because every answer
    /// after a hold carries it: a served attempt, a local answer on the leg, and an exhaustion that dispatched
    /// nothing, which no attempt row could record.
    pub(super) held: Arc<Mutex<Option<CohortHold>>>,
    /// Set for a request refused while the ledger is behind: its facts go out best-effort, since a writer that
    /// stopped draining fills the bus queue behind its channel and a refusal that waited there would hold its
    /// connection. Shared across the trace's clones, which the body task and the awaits each hold.
    pub(super) facts_best_effort: Arc<AtomicBool>,
    /// The relay's clock, which stamps each completion, the one that the guard's drop publishes among them.
    pub(super) clock: Clock,
    /// The relay's body tracker, under which the guard's drop spawns its publish, so the shutdown's drain waits for
    /// the completion a handler it cut still owes the ledger.
    pub(super) bodies: TaskTracker,
    /// The handler's armed guard. The handler's own trace holds the slot, and the stream body's copy is detached
    /// after the hand-off emptied it, so the handler future's drop is the guard's drop.
    pub(super) completion: Arc<Mutex<Option<CompletionGuard>>>,
    /// The end of the request's last fact handed to a task, which the guard's completion waits for. The detached clones
    /// share it too: the guard detaches its trace at the arming, ahead of the selection's and the head's facts.
    pub(super) last_fact: Arc<Mutex<Option<FactLanded>>>,
    /// The relay's shutdown mark, which the stream body and the guard read when they book the end.
    pub shutdown_mark: Option<ShutdownMark>,
}

/// What admission read of one request, the input of `Trace::observed`.
pub(super) struct Observed<'a> {
    pub(super) auto_mode: Option<AutoMode>,
    pub(super) body: Bytes,
    pub(super) body_capture_hours: u32,
    pub(super) cache_marker: bool,
    pub(super) chains: &'a Chains,
    pub(super) client: ClientFacts,
    pub(super) fallback_digest: Option<CreditDigest>,
    pub(super) guardrail_id: Option<String>,
    pub(super) guardrails: Vec<GuardrailMatch>,
    pub(super) headers: &'a HeaderMap,
    pub(super) identity: Option<&'a RequestIdentity>,
    /// Marks a body past the read, which is plaintext whatever coding the caller's `content-encoding` named, so that
    /// line is not published beside it.
    pub(super) inflated: bool,
    pub(super) keeps_body: bool,
    pub(super) key: Option<&'a ApiKeyRow>,
    pub(super) presented_retired: bool,
    pub(super) shape: RequestShape,
    pub(super) stream: bool,
}

/// What a completion says of the answer beside its outcome and its status. The default states each fact as absent, as
/// an answer that the relay builds itself has it.
#[derive(Default)]
pub(crate) struct Completion {
    /// The outcome of a body that ended other than cleanly, with the code that names its cause, in place of the outcome
    /// that the `RelayOutcome` implies.
    pub(crate) end: Option<(Outcome, String)>,
    pub(crate) interruption: Option<Interruption>,
    pub(crate) message_id: Option<String>,
    pub(crate) response: ResponseFacts,
    pub(crate) response_bytes: Option<u64>,
    pub(crate) response_chunks: Option<u32>,
    pub(crate) skipped_events: u32,
    pub(crate) ttfc_ms: Option<i64>,
    /// A forwarded failure's own word (`upstream_code`), the code only where `end` and the outcome name none. It stays
    /// off the `RelayOutcome`, whose code the keepalive reads for the relay's own words.
    pub(crate) upstream: Option<String>,
    pub(crate) usage: Option<Usage>,
}

impl Trace {
    pub(crate) fn bus_attached(&self) -> bool {
        self.bus.is_some()
    }

    pub(super) fn waited(&self, holds: &[HoldFacts]) {
        *self.held.lock().expect("hold lock poisoned") = cohort_hold(holds);
    }

    pub(super) fn held(&self) -> Option<CohortHold> {
        self.held.lock().expect("hold lock poisoned").clone()
    }

    fn origin(&self) -> Origin {
        match self.kind {
            Kind::Probe => Origin::Keepalive,
            Kind::CountTokens | Kind::Inference => Origin::Client,
        }
    }

    fn publish(&self, event: Event) {
        if let Some(bus) = &self.bus {
            bus.publish(event);
        }
    }

    /// Waits for the bus's capacity rather than dropping: a fact this request is accounted by must land, or the row for
    /// it can never be written. A refusal's facts while the ledger is behind are the exception: no money moved, so a
    /// lost one costs a row and is counted where the bus counts a drop. The fact is one of the three ahead of the
    /// completion or the completion itself, and the returned future is its wait. The publish is polled once in place,
    /// and a fact that lands there takes no task. The wait runs on a task under `bodies`, so a caller that leaves
    /// during it drops no fact. That task's end is the request's last fact, which the guard's completion waits for. A
    /// refusal's facts while the ledger is behind take no task.
    fn hand_fact(&self, event: Event) -> impl std::future::Future<Output = ()> {
        let landed = self.bus.as_ref().and_then(|bus| {
            let best_effort = self.facts_best_effort.load(Ordering::Relaxed);
            // The publish holds the bus and the event alone: a task that held a clone of the trace would hold the
            // guard's slot, so the guard would not drop with a caller that leaves.
            let mut publish = Box::pin(publish_as(bus.clone(), event, best_effort));
            // A fact that needs no wait lands in the caller's own order and costs no task.
            if publish.as_mut().now_or_never().is_some() {
                return None;
            }
            let landed = self.bodies.spawn(publish).map(|_| ()).boxed().shared();
            *self.last_fact.lock().expect(LAST_FACT_POISONED) = Some(landed.clone());
            Some(landed)
        });
        async move {
            if let Some(landed) = landed {
                landed.await;
            }
        }
    }

    fn last_fact(&self) -> Option<FactLanded> {
        self.last_fact.lock().expect(LAST_FACT_POISONED).clone()
    }

    pub(super) fn facts_best_effort(&self) {
        self.facts_best_effort.store(true, Ordering::Relaxed);
    }

    /// Called by `observed` once the request's first fact is published or waits on its task. A second call keeps the
    /// guard already armed, whose drop would otherwise publish a completion for a request still running.
    fn arm_completion(&self, key: Option<&ApiKeyRow>) {
        self.completion
            .lock()
            .expect(COMPLETION_POISONED)
            .get_or_insert_with(|| CompletionGuard::arm(self, key));
    }

    /// A no-op once the guard left the slot.
    fn with_guard(&self, f: impl FnOnce(&mut CompletionGuard)) {
        if let Some(guard) = self.completion.lock().expect(COMPLETION_POISONED).as_mut() {
            f(guard);
        }
    }

    fn on_leg(&self, attempt: u8, account_id: &str) {
        self.with_guard(|guard| guard.on_leg(attempt, account_id));
    }

    pub(super) fn on_head(&self, judged: Option<JudgedCharge>) {
        self.with_guard(|guard| guard.on_head(judged));
    }

    /// Takes the armed guard out of the slot and disarms it, so its drop publishes no completion.
    pub(super) fn disarm_completion(&self) {
        let guard = self.completion.lock().expect(COMPLETION_POISONED).take();
        if let Some(mut guard) = guard {
            guard.disarm();
        }
    }

    /// A clone with an empty slot of its own.
    pub(super) fn detached(&self) -> Trace {
        Trace {
            completion: Arc::new(Mutex::new(None)),
            ..self.clone()
        }
    }

    pub(crate) fn publish_chunk(&self, chunk: ResponseChunk) {
        self.publish(Event::ResponseChunk(chunk));
    }

    /// Published exactly once per request by the handler, as soon as it knows as much of the identity as the
    /// request will ever yield. A refusal before the key was read publishes with nothing but the id.
    pub(super) async fn observed(&self, facts: Observed<'_>) {
        if self.bus.is_none() {
            return;
        }
        let Observed {
            auto_mode,
            body,
            body_capture_hours,
            cache_marker,
            chains,
            client,
            fallback_digest,
            guardrail_id,
            guardrails,
            headers,
            identity,
            inflated,
            keeps_body,
            key,
            presented_retired,
            shape,
            stream,
        } = facts;
        let body_len = body.len() as u64;
        let body = if keeps_body { body } else { Bytes::new() };
        let landed = self.hand_fact(Event::RequestObserved(RequestObserved {
            request_id: self.request_id.clone(),
            origin: self.origin(),
            kind: self.kind,
            key_id: key.map(|k| k.id.clone()),
            // A probe's row files under the generation its recipe was retained under, the same one its
            // keepalive deltas carry, so the two never disagree about whose probe it was.
            key_generation: self
                .probe_generation
                .unwrap_or_else(|| key.map_or(0, |k| k.created_at)),
            pool_id: key.map(|k| k.pool_id.clone()),
            // The client's own session, which a companion's keepalive recipe is registered under, so the recipe
            // keeps matching and arming.
            session_id: identity.and_then(|i| i.session_id.clone()),
            agent_id: identity.map(|i| i.agent_id.clone()),
            parent_agent_id: identity.and_then(|i| i.parent_agent_id.clone()),
            instance_id: identity.and_then(|i| i.instance_id.clone()),
            model: identity.map(|i| i.model.clone()).unwrap_or_default(),
            canonical_model: identity
                .map(|i| i.canonical_model.clone())
                .unwrap_or_default(),
            wire_model: identity.map(|i| i.folded_model.clone()).unwrap_or_default(),
            stream,
            headers: published_headers(headers, inflated),
            body,
            body_len,
            body_capture_hours,
            shape,
            static_hash: chains.static_hash().map(String::from),
            boundaries: chains.message_boundaries.clone(),
            marked: chains.marked.clone(),
            client,
            auto_mode,
            fork: identity
                .map(|i| Fork {
                    forked_from: i.forked_from.clone(),
                    fork_depth: i.fork_depth,
                })
                .unwrap_or_default(),
            presented_retired,
            rotation_at: key.and_then(|k| k.rotated_at),
            guardrail_id,
            guardrails,
            received_at: self.received_at,
            fallback_digest: fallback_digest.as_ref().map(hex_of),
            cache_marker,
        }));
        // The assembler holds an entry for the request from this fact on, and only a completion closes it.
        self.arm_completion(key);
        landed.await;
    }

    pub(super) async fn selected(
        &self,
        attempt: u8,
        selection: &Selection,
        usage_based: bool,
        started_at: i64,
        cache_ttl_ms: Option<i64>,
        prev_req: Option<String>,
    ) {
        let account = &selection.account;
        let landed = self.hand_fact(Event::AccountSelected(AccountSelected {
            request_id: self.request_id.clone(),
            attempt,
            account_id: account.id.clone(),
            incarnation: account.incarnation,
            account_kind: account.kind.as_str().into(),
            usage_based,
            pin_epoch: selection.pin.as_ref().map(|pin| pin.epoch),
            started_at,
            cache_ttl_ms,
            prev_req,
            // A probe replays a recipe rather than making its own placement, so its own trace names no choice worth
            // showing on a request drawer.
            selection: (self.kind != Kind::Probe)
                .then(|| serde_json::to_string(&selection.trace).ok())
                .flatten(),
            previous_input_tokens: selection.previous_row.map(|row| row.input_tokens),
            entry_expired: selection.previous_row.map(|row| row.entry_expired),
            agent_released: selection.previous_row.map(|row| row.agent_released),
            keepalive_stopped: selection.previous_row.map(|row| row.keepalive_stopped),
        }));
        // Once the selection is published or waits on its task, so the completion of a caller that leaves during the
        // wait names the attempt that the selection opens.
        self.on_leg(attempt, &account.id);
        landed.await;
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn head(
        &self,
        attempt: u8,
        head: &ResponseHead,
        first_event: Option<Bytes>,
        outcome: AttemptOutcome,
        cooldown: Option<CooldownSet>,
        written_at: i64,
        observed_at: i64,
    ) {
        self.hand_fact(Event::ResponseHead(BusHead {
            request_id: self.request_id.clone(),
            attempt,
            status: head.status,
            headers: head.headers.clone(),
            first_event,
            outcome,
            cooldown,
            written_at,
            observed_at,
        }))
        .await;
    }

    /// The last event of a request. `status` is what the client was answered with, which is the upstream's only for a
    /// forwarded answer.
    pub(crate) async fn complete(
        &self,
        outcome: &RelayOutcome,
        status: u16,
        completion: Completion,
    ) {
        let Completion {
            end,
            interruption,
            message_id,
            response,
            response_bytes,
            response_chunks,
            skipped_events,
            ttfc_ms,
            upstream,
            usage,
        } = completion;
        let (final_outcome, error_code) = match end {
            Some((ended, code)) => (ended, Some(code)),
            None => (outcome_of(outcome), outcome.error_code.clone().or(upstream)),
        };
        let landed = self.hand_fact(Event::RequestComplete(RequestComplete {
            request_id: self.request_id.clone(),
            key_id: outcome.key_id.clone(),
            pool_id: outcome.pool_id.clone(),
            origin: self.origin(),
            kind: self.kind,
            attempt: outcome.attempt,
            account_id: (!outcome.account_id.is_empty()).then(|| outcome.account_id.clone()),
            outcome: final_outcome,
            status,
            usage: usage
                .map(|mut usage| {
                    close_miss_reason(&mut usage, outcome.diagnostics.is_some());
                    usage
                })
                .filter(|u| !u.is_empty()),
            response,
            ttfb_ms: outcome.head_at.map(|at| at - outcome.received_at),
            ttfc_ms,
            error_code,
            client_drift: outcome.client_drift.map(|k| k.as_str().to_string()),
            client_contract: outcome.client_contract.map(str::to_string),
            client_version: outcome.client_version.clone(),
            response_bytes,
            response_chunks,
            held: outcome
                .held
                .as_ref()
                .and_then(|h| serde_json::to_string(h).ok()),
            diagnostics: outcome.diagnostics,
            thinking_diagnostics: outcome.thinking_diagnostics,
            message_id,
            skipped_events,
            interruption,
            classifier: client_off(outcome.judged),
            finished_at: (self.clock)(),
        }));
        // Disarmed once the completion is handed to its task, which delivers it whether or not the caller stays, so a
        // caller that leaves during the durable wait files this answer rather than the guard's `canceled`.
        self.disarm_completion();
        landed.await;
    }
}

/// Armed once the request's first fact is published or waits on its task, disarmed by `Trace::complete` once it handed
/// the completion or by the hand-off to the stream body, which completes on its own path. A drop while armed is a
/// client that left, or the router's shutdown that cut it, before the completion was handed: hyper dropped the handler
/// future, or the keepalive dropped a probe's exchange at its deadline or its cancel, so the completion is published
/// from here, with what the handler knew (the attempt it was on and the account of the leg in flight), and the entry
/// lands rather than aging out as a `ledger_gap`.
pub(super) struct CompletionGuard {
    /// `Trace::detached`: the guard sits in the trace's slot, so a clone holding that slot would keep itself alive.
    trace: Trace,
    /// The key and its pool `observed` published, which a cut request's completion repeats, since the drop has no
    /// outcome to read them from.
    key_id: Option<String>,
    pool_id: Option<String>,
    /// The last leg whose selection was published or waits on its task, `(attempt, account_id, judged)`, and
    /// `(0, None, None)` before the first, `judged` being that leg's charge answer once the leg answers the client and
    /// `None` until then. A client that leaves between legs is completed on it, and so is one that leaves during the
    /// selection's wait, on the attempt that the selection opens.
    leg: (u8, Option<String>, Option<JudgedCharge>),
    armed: bool,
}

impl CompletionGuard {
    fn arm(trace: &Trace, key: Option<&ApiKeyRow>) -> CompletionGuard {
        CompletionGuard {
            trace: trace.detached(),
            key_id: key.map(|k| k.id.clone()),
            pool_id: key.map(|k| k.pool_id.clone()),
            leg: (0, None, None),
            armed: true,
        }
    }

    fn on_leg(&mut self, attempt: u8, account_id: &str) {
        self.leg = (attempt, Some(account_id.to_string()), None);
    }

    /// The charge answer of the leg that now answers the client. A leg whose head never answered it leaves none, so a
    /// call cut before then completes with the observation's word.
    fn on_head(&mut self, judged: Option<JudgedCharge>) {
        self.leg.2 = judged;
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

/// The completion's word for a classifier call the router answered off on the leg that answered, `None` for every
/// other request, whose row keeps the observation's word.
fn client_off(judged: Option<JudgedCharge>) -> Option<Classifier> {
    (judged == Some(JudgedCharge::Off)).then_some(Classifier::ClientOff)
}

impl Drop for CompletionGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let Some(bus) = self.trace.bus.clone() else {
            return;
        };
        let (attempt, account_id, judged) = std::mem::take(&mut self.leg);
        let event = Event::RequestComplete(RequestComplete {
            request_id: self.trace.request_id.clone(),
            key_id: self.key_id.take(),
            pool_id: self.pool_id.take(),
            origin: self.trace.origin(),
            kind: self.trace.kind,
            attempt,
            account_id,
            outcome: Outcome::Canceled,
            status: 0,
            usage: None,
            response: ResponseFacts::default(),
            ttfb_ms: None,
            ttfc_ms: None,
            error_code: Some(cut_code(self.trace.shutdown_mark.as_ref()).into()),
            client_drift: None,
            client_contract: None,
            client_version: None,
            response_bytes: None,
            response_chunks: None,
            held: self
                .trace
                .held()
                .and_then(|h| serde_json::to_string(&h).ok()),
            diagnostics: None,
            thinking_diagnostics: None,
            message_id: None,
            skipped_events: 0,
            interruption: None,
            classifier: client_off(judged),
            finished_at: (self.trace.clock)(),
        });
        publish_from_drop(
            &self.trace.bodies,
            bus,
            event,
            self.trace.facts_best_effort.load(Ordering::Relaxed),
            self.trace.last_fact(),
        );
    }
}

/// Publishes `event` from a `Drop`, which cannot await. A stream's last poll that awaited the publish would lose the
/// event with a caller that leaves during the wait, so with a runtime current a task on it publishes under `bodies`,
/// the body tracker the shutdown drains. The task first waits for the request's last fact, so the completion never
/// overtakes it. The task takes the bus's counted drop for a `best_effort` fact and waits for the bus's capacity for
/// any other. With no runtime current the fact takes the counted drop, as for an owner dropped outside one.
pub(crate) fn publish_from_drop(
    bodies: &TaskTracker,
    bus: Bus,
    event: Event,
    best_effort: bool,
    last_fact: Option<FactLanded>,
) {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            bodies.spawn_on(
                async move {
                    if let Some(last_fact) = last_fact {
                        last_fact.await;
                    }
                    publish_as(bus, event, best_effort).await;
                },
                &handle,
            );
        }
        Err(_) => bus.publish(event),
    }
}

pub(crate) async fn publish_as(bus: Bus, event: Event, best_effort: bool) {
    if best_effort {
        bus.publish(event);
    } else {
        bus.publish_fact(event).await;
    }
}

/// The class and hint facts `observed` publishes, built once per call: the class from the identity already
/// derived it, or read fresh for a request refused before it had one; the turn origin from the body, once it was
/// read.
pub(super) fn client_facts(
    headers: &HeaderMap,
    hints: &ClientHints,
    identity: Option<&RequestIdentity>,
    facts: Option<&BodyFacts>,
) -> ClientFacts {
    let (class, label) = match identity {
        Some(identity) => (identity.class, identity.client.clone()),
        None => {
            let client = client_of(headers);
            (client.class, client.label)
        }
    };
    // The pair marks under the Claude Code class alone: another client carrying it would hide its share from
    // the prediction and the shedding, where the contract binds Claude Code alone.
    let classifier = (class == ClientClass::ClaudeCode
        && hints.request_class.as_deref() == Some("auxiliary")
        && hints.classifier_beta)
        .then_some(Classifier::Client);
    ClientFacts {
        class: label,
        agent_type: hints.agent_type.clone(),
        classifier,
        compaction: hints.compaction.clone(),
        context_compacted: hints.context_compacted.clone(),
        prev_tool_ms: hints.prev_tool_ms,
        request_class: hints.request_class.clone(),
        turn_origin: facts.and_then(|f| f.turn_origin.clone()),
    }
}

/// The request outcome an answer implies: a local answer's class, else the upstream's status. A body that ends badly
/// overrides it at the end of the body.
fn outcome_of(outcome: &RelayOutcome) -> Outcome {
    match outcome.class {
        Some(class) => class,
        None if outcome.upstream_status < 400 => Outcome::Succeeded,
        None => Outcome::Failed,
    }
}
