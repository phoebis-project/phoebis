//! One selection: the spec's seven steps over the snapshot and the routing state.

use std::collections::BTreeMap;
use std::ops::ControlFlow;

use phoebis_store::{
    AccountRow, AffinityMode, LapsedAgentRow, PinKey, PinRow, PoolRow, ShedStamp, ThinkingSum,
};
use rand::Rng;

use super::{
    account_fact, affinity_ttl_ms, any_agent_pin, candidate_facts, candidate_in,
    carries_conversation, ceiling_line, choose, closed_at, closed_obstacle, closed_word,
    cohort_hold, confirms_compaction, credit_candidate, dropped_thinking, exhausted_facts,
    exhaustion_of, fable_line, fenced, fences_bound, finish, fit_of, fresh_prior, handed_sums,
    healed, hold_facts, holds_allowance, in_flight_fact, judged_candidate, keep_only, kept_burn,
    lane_is_fast, lapsed_record, longest, mark_cleared_of, move_of, move_word, narrow, note_lines,
    obstacle, overage_funds, own_obstacle, pin_facts, pin_figures, pin_line, placed_auxiliary_only,
    placement_of, read_of, reads_mark, refuses, release_reasons, renewal_hold, reserve_step,
    rewrite_write, rungs_none, seconds_ms, shared_windows, slow_down_read, slowable, spent_fence,
    stamp_hashes, stated_bind, subagent_cohort, subscription_ended, tier_of, under_cap, warm_on,
    warmth_of, weighed_name, winding_down, zero_written_sums, zeroes_lapsed_sums, zeroes_sums,
    Closed, Decided, Draw, Exhaustion, FailedOver, Figures, FitRead, FitWord, HoldFacts,
    HoldReason, Holder, Judge, Judged, JudgedCharge, JudgedTurn, LandingFigures, Line,
    MigrateReason, MoveVerdict, Obstacle, PinnedObstacle, Placement, Portability, PreviousRow,
    Priced, ReadContext, Recorder, Renewal, SelectRequest, SelectResult, Selection, SelectionTrace,
    ShedRoundRecord, Skipped, Tier, Warmth, WarmthCause, BOUND_REASON, BUDGET_WINDOW,
    CREDIT_REASON, JUDGED_REASON, MAIN_AGENT, PLACED_DIRECTION, SHED_ROUND,
};
use crate::affinity::{AffinityMap, FIVE_MINUTES_MS};
use crate::record::{Fact, PinWritten, WALK_STEPS};
use crate::state::{
    burn_average_ms, load_shedding, standing_mark, warm, within_ttl, PinRef, Reservation,
    ResetHold, RoutingState, StateWrite, IN_FLIGHT_RECLAIM_MS, LAPSED_AGENT_MS, SEVEN_DAY,
};
use crate::windows::window_for;
use crate::{Candidate, RegistrySnapshot};

/// The selection with its record: every step appends what it read as it read it, so the record and the answer
/// cannot disagree.
pub fn decide(
    state: &mut RoutingState,
    snapshot: &RegistrySnapshot,
    request: &SelectRequest,
    rng: &mut impl Rng,
) -> Decided {
    // Sized once for the longest walk, so a decision appends its steps without growing the vector.
    let mut rec = Recorder {
        walk: Vec::with_capacity(WALK_STEPS.len()),
        // Read against the state the request found, ahead of the run's writes, which move or replace the pin.
        released: state
            .pin(&request.pin_key())
            .map(|pin| release_reasons(state, snapshot, pin, request))
            .unwrap_or_default(),
        ..Recorder::default()
    };
    let key = snapshot.key(&request.key_id);
    let pool = key.and_then(|k| snapshot.pool(&k.pool_id));
    // Read ahead of the run, whose writes stamp and move the session's pins: the call judges the turn that stood when
    // it arrived, the one `judged_candidate` directs it by, and its usage folds into that turn's pin whatever turn ends
    // while it is upstream.
    let judged = request.classifier.then(|| JudgedTurn {
        end: state
            .latest_turn_end(&request.key_id, &request.session_id)
            .map(|end| (end.account_id.clone(), end.incarnation)),
        pin: state
            .latest_turn_pin(&request.key_id, &request.session_id)
            .map(|pin| (pin_ref(pin, None), pin.account_id.clone(), pin.incarnation)),
    });
    let (mut result, writes) = run(
        state,
        snapshot,
        pool,
        request,
        judged.as_ref(),
        rng,
        &mut rec,
    );
    if let Some(JudgedTurn { end, pin }) = judged {
        let (judged_pin, pin_turn) = pin
            .map(|(pin, account_id, incarnation)| (pin, (account_id, incarnation)))
            .unzip();
        // The account and incarnation the judged turn ran on: the recorded stream end's, which a move of the turn's pin
        // since leaves as it was, else the pin's as it stands, the reading after a restart. `None` in a session with no
        // turn to judge.
        let turn = end.or(pin_turn);
        rec.judged_pin_step(
            turn.as_ref().map(|(account_id, _)| account_id.as_str()),
            judged_pin.as_ref(),
        );
        if let SelectResult::Selected(selection) = &mut result {
            let on = turn.is_some_and(|(account_id, incarnation)| {
                account_id == selection.account.id && incarnation == selection.account.incarnation
            });
            selection.judged = Some(Judged {
                charge: if on {
                    JudgedCharge::On
                } else {
                    JudgedCharge::Off
                },
                pin: judged_pin,
            });
        }
    }
    // The reserve station draws on every walk. A placement and a move record it where they book, and an answer that
    // never reached the booking states here that it booked nothing, naming the account it landed or waits on.
    if rec.walk.iter().all(|step| step.step != "reserve") {
        let account = match &result {
            SelectResult::Selected(selection) => Some(selection.account.id.as_str()),
            SelectResult::Held(hold) => Some(hold.account_id.as_str()),
            SelectResult::Exhausted(_) | SelectResult::Refused(_) => None,
        };
        rec.step(
            "reserve",
            "none",
            account.map(account_fact).into_iter().collect(),
        );
    }
    let landing = rec.landing.take();
    let (record, summary, shed_round) = finish(
        rec,
        request,
        key.map_or("", |k| k.pool_id.as_str()),
        pool,
        &result,
    );
    Decided {
        result,
        writes,
        record,
        summary,
        shed_round,
        landing,
    }
}

/// The round `move_of` just ran, as the registry keeps it: the round's stamp, then each marked pin's row with its
/// mark, read back from the state the round marked them on.
fn round_write(
    state: &RoutingState,
    pool: &PoolRow,
    current: &PinRow,
    at: i64,
    round: &ShedRoundRecord,
) -> Vec<StateWrite> {
    let mut writes = vec![StateWrite::ShedRound {
        pool_id: pool.id.clone(),
        account_id: round.account_id.clone(),
        incarnation: current.incarnation,
        round_at: at,
    }];
    for mark in &round.facts.marks {
        let key = PinKey::new(&mark.key_id, &mark.session_id, &mark.agent_id, &mark.model);
        if let Some(row) = state.pin(&key) {
            writes.push(StateWrite::UpsertPin(row.clone()));
        }
    }
    writes
}

/// What holds for the whole walk of one request, and what each step of it works on.
struct Walk<'a, 's> {
    state: &'s mut RoutingState,
    snapshot: &'a RegistrySnapshot,
    pool: &'a PoolRow,
    /// The request, without its failover entry where it takes no pin.
    request: &'a SelectRequest,
    /// The one read of the affinity map, which `run` holds from ahead of step 1 to its return.
    affinity: &'a AffinityMap,
    /// The session that the request pins under, `None` for a request that takes no pin.
    session: Option<&'a str>,
    ttl_ms: i64,
    window: &'static str,
    draw: Draw,
    rec: &'s mut Recorder,
    writes: &'s mut Vec<StateWrite>,
}

fn run(
    state: &mut RoutingState,
    snapshot: &RegistrySnapshot,
    pool: Option<&PoolRow>,
    request: &SelectRequest,
    turn: Option<&JudgedTurn>,
    rng: &mut impl Rng,
    rec: &mut Recorder,
) -> (SelectResult, Vec<StateWrite>) {
    let mut writes = Vec::new();
    let Some(pool) = pool else {
        rec.pin_reason = Some("not_looked_up");
        rec.step("eligible", "none", Vec::new());
        return (SelectResult::Exhausted(Exhaustion::Untimed), writes);
    };
    let ttl_ms = affinity_ttl_ms(pool);
    // A marker-less request writes no cache, so under `when_cached` it has no pin to keep and spreads by the
    // strategy instead of pinning. Every request under `always`, a marked one and a non-portable one still pin, the
    // client's classifier call aside.
    let session = Some(request.session_id.as_str()).filter(|_| {
        !request.classifier
            && ttl_ms > 0
            && (pool.affinity.mode == AffinityMode::Always
                || request.marker
                || !request.portability.is_portable())
    });
    // The task hands a failover's entry on until a selection lands the session. A request that takes no pin lands
    // nothing, so it reads no entry, and the entry waits for the session's next request that takes a pin. The copy
    // shadows `request`, so no read below can reach the entry.
    let unpinned;
    let request = match session {
        None if request.failed_over.is_some() => {
            unpinned = SelectRequest {
                failed_over: None,
                ..request.clone()
            };
            &unpinned
        }
        _ => request,
    };
    if request.classifier {
        // The client's classifier call follows its session's judged turn and holds no pin of its own.
        rec.pin_reason = Some("classifier");
    } else if session.is_none() {
        rec.pin_reason = Some("pinning_off");
    }
    // One read of the map for the whole selection, which each price reads through its argument, since a second read
    // of the lock on this thread can wait forever behind a waiting writer. No path of a selection writes the map: a
    // write under this guard would wait on it forever.
    let affinity_handle = state.affinity();
    let affinity = affinity_handle.read().expect("affinity lock poisoned");

    let mut walk = Walk {
        state,
        snapshot,
        pool,
        request,
        affinity: &affinity,
        session,
        ttl_ms,
        window: window_for(&request.canonical_model),
        draw: Draw::of(request),
        rec,
        writes: &mut writes,
    };
    let (ControlFlow::Break(result) | ControlFlow::Continue(result)) = steps(&mut walk, turn, rng);
    (result, writes)
}

/// The steps of the walk in their order, up to the first one that answers the request.
fn steps(
    walk: &mut Walk<'_, '_>,
    turn: Option<&JudgedTurn>,
    rng: &mut impl Rng,
) -> ControlFlow<SelectResult, SelectResult> {
    let (pin_step, own) = walk.read_pin();
    let eligible = walk.eligible_set(&pin_step, &own);
    let directed = walk.directed_of(&pin_step, &own, &eligible, turn);
    walk.probe_answer(&own, &eligible)?;
    let own = walk.bound_request(&pin_step, own, &eligible, &directed)?;
    let moves = walk.move_pin(&pin_step, own, &eligible, &directed)?;
    walk.renew_live(&pin_step, &moves, &eligible, &directed)?;
    let narrowed = walk.narrow_set(&pin_step, &moves, &eligible);
    let picked = walk.pick(&pin_step, &moves, &eligible, &directed, &narrowed, rng)?;
    walk.book(&pin_step, &moves, &narrowed, &picked);
    let written = walk.write_pin(&pin_step, &moves, &narrowed, &picked);
    ControlFlow::Continue(walk.selected(&pin_step, &eligible, &moves, narrowed, picked, written))
}

/// A live pin with what the request says about its cache, judged once on the row step 1 read: every rule of steps 3, 4
/// and 5 that reads warmth reads this, so a compacted or restarted request is cold on the request that carries the
/// fact.
struct LivePin {
    row: PinRow,
    /// The key as the row spells it, which the pace and the head mark read.
    key: PinKey,
    warmth: (Warmth, WarmthCause),
}

/// The row under the request's own key, as one step hands it to the next.
// One value stands per walk, and a box would add an allocation to each selection with a live pin.
#[allow(clippy::large_enum_variant)]
enum Own {
    /// No row stood, or the request takes no pin.
    None,
    Live(LivePin),
    /// The key of a row that stands until the placement replaces it: idle past the TTL inside `LAPSED_AGENT_MS`, left
    /// behind by its pool, or handed on by step 3.
    Stale(PinKey),
    /// The key of a row idle past `LAPSED_AGENT_MS`, which the placement takes off the state as it takes a stale row's,
    /// and whose sums, mark and figures it reads none of, as after a purge that took the row and wrote no record.
    Outlived(PinKey),
}

impl Own {
    fn live(&self) -> Option<&LivePin> {
        match self {
            Own::Live(live) => Some(live),
            Own::None | Own::Stale(_) | Own::Outlived(_) => None,
        }
    }
}

/// What step 1 makes of the row under the request's own key.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Found {
    /// The row idled past the TTL.
    ExpiredIdle,
    /// The row's account is no candidate of a portable request.
    LeftPool,
    Live,
}

impl Found {
    fn as_str(self) -> &'static str {
        match self {
            Found::ExpiredIdle => "expired_idle",
            Found::LeftPool => "left_pool",
            Found::Live => "live",
        }
    }
}

/// What step 1 read of the session, which no later step changes.
struct PinStep {
    follows_bound: bool,
    lapsed: Option<(LapsedAgentRow, bool)>,
    lapsed_holder: Option<Holder>,
    own_key: Option<PinKey>,
    /// The account of the live pin as step 1 read it, whatever a later step makes of the pin: the fast answer names
    /// that account's credits reason first.
    pinned_account: Option<String>,
    previous_account: Option<String>,
    row_size: Option<(String, PreviousRow)>,
    serves: bool,
}

impl PinStep {
    /// Why `request` follows its pin, `None` for one that does not: no credit directs such a request, no move rule runs
    /// for it, and its renewal reads no slow-down.
    fn follows(&self, request: &SelectRequest) -> Option<&'static str> {
        if request.count {
            Some("count")
        } else if request.probe.is_some() {
            Some("probe")
        } else if self.follows_bound {
            Some("account_bound")
        } else {
            None
        }
    }
}

/// What step 2 read of the candidates.
struct Eligible<'a> {
    /// The candidates that no obstacle holds off.
    set: Vec<&'a Candidate>,
    /// The obstacle of each other candidate.
    obstacles: Vec<(String, Obstacle)>,
    /// The close of each candidate as the selection read it once, empty for a request that reads no line.
    closes: Vec<(&'a str, Option<Closed>)>,
}

impl Eligible<'_> {
    /// The close of the candidate `account_id`, `None` for a request that reads no line.
    fn closed_of(&self, account_id: &str) -> Option<Closed> {
        read_of(&self.closes, account_id).flatten()
    }
}

/// What directs a request ahead of the moves and the strategy.
struct Directed<'a, 'p> {
    /// The account that a lapsed pin binds a request of the hold class to.
    bound: Option<&'p str>,
    /// The candidate of `bound` in the eligible set.
    bound_to: Option<&'a Candidate>,
    /// The candidate that the bind, the credit or the judged turn places the request on, with the reason.
    to: Option<(&'a Candidate, &'static str)>,
}

/// What step 4 leaves of the pin.
enum Moves<'a> {
    /// The pin stays, or no live pin reached the rules: the row goes on to step 5 as it stands, a live one with the
    /// thinking sums as the selection writes them and with the mark of a round that ran.
    Kept(Own),
    /// A rule or a directed placement on another account took the row off its account.
    Moved(Moved<'a>),
}

impl<'a> Moves<'a> {
    /// The row that stands under the own key, `None` where a move took it.
    fn own(&self) -> Option<&Own> {
        match self {
            Moves::Kept(own) => Some(own),
            Moves::Moved(_) => None,
        }
    }

    fn moved(&self) -> Option<&Moved<'a>> {
        match self {
            Moves::Kept(_) => None,
            Moves::Moved(moved) => Some(moved),
        }
    }

    /// The row that a move took off its source.
    fn row(&self) -> Option<&PinRow> {
        self.moved().map(|moved| &moved.row)
    }

    /// The rule that fired, `None` for a directed placement too.
    fn rule(&self) -> Option<&MoveRule<'a>> {
        self.moved().and_then(|moved| moved.rule.as_ref())
    }

    fn reason(&self) -> Option<MigrateReason> {
        self.rule().map(|(reason, ..)| *reason)
    }
}

/// A rule that fired, with its destinations and the fit reads of its gate, whose runway breaks the strategy's tie.
type MoveRule<'a> = (MigrateReason, Vec<&'a Candidate>, Vec<(String, FitRead)>);

struct Moved<'a> {
    /// The row that the move took off its source, with the thinking sums as the selection writes them. The new row
    /// carries its burn, last prompt and compaction mark, the mark under a request that does not read it. Under the
    /// rule `Shed` its account is the source that the new pin remembers.
    row: PinRow,
    /// `None` where a directed placement took the row, which leaves the eligible set whole.
    rule: Option<MoveRule<'a>>,
}

/// What the partitions of step 6 leave for the pick, the booking, step 7 and the answer.
struct Narrowed<'a> {
    /// The candidates placement may choose among, ahead of the first partition.
    allowed: Vec<&'a Candidate>,
    /// The candidates behind the last partition.
    set: Vec<&'a Candidate>,
    /// The candidates that a partition dropped, each under that partition's word.
    skipped: Vec<Skipped>,
    /// The dated obstacles that `exhaustion_of` weighs when nothing is left to choose from.
    spent_deadlines: Vec<(String, Obstacle)>,
    /// The spent candidates kept on extra usage.
    spent_model: Vec<String>,
    allowances: Vec<(&'a str, bool)>,
    verdicts: Vec<(&'a str, FitWord)>,
    /// The fit reads that the `no_fit` partition keeps of the candidates that fit, empty for a move, whose reads stay
    /// in `Moved::rule`. `choose` reads them for a failed-over request, never for a fresh session.
    reads: Vec<(String, FitRead)>,
    /// No candidate that the lines' partitions left stands under its cap. No cap holds a token count, so this is false
    /// for one with a candidate left.
    held: bool,
    creates: bool,
    replaces_row: bool,
    prior: Vec<PinRow>,
}

/// The account that the selection lands on.
struct Picked<'a> {
    chosen: &'a Candidate,
    /// The tier that the strategy chose from, `None` for a landing that the strategy did not choose.
    tier: Option<Tier>,
    placement: Option<Placement>,
    /// The candidates that the strategy ranked behind its choice.
    skipped: Vec<Skipped>,
}

/// What step 7 leaves for the answer.
struct Written {
    /// The pin that the selection hands out, `None` for a request that creates none.
    pin: Option<PinRef>,
    /// The account that the session left.
    left: Option<String>,
}

impl<'a> Walk<'a, '_> {
    /// Step 1: the pin, expired when idle past the TTL or when its account can no longer serve the model here. A
    /// non-portable request keeps a pin whose account left the pool, because no other account holds the state the
    /// request refers to: step 3 answers with that account's own obstacle for the hold class, and hands the row on for
    /// a request bound by web search results or advisor results alone.
    fn read_pin(&mut self) -> (PinStep, Own) {
        let Walk {
            snapshot,
            pool,
            request,
            affinity,
            session,
            ttl_ms,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let writes = &mut *self.writes;
        let mut own = Own::None;
        let mut previous_account: Option<String> = None;
        // The key step 1 reads under, whose row the placement's own fit and Pace score leave out of the account's burn.
        let mut own_key: Option<PinKey> = None;
        // The account of the row step 1 read, with what it hands on, whatever its `found`: a turn after an idle expiry
        // that lands back on the account reads its cache against that size.
        let mut row_size: Option<(String, PreviousRow)> = None;
        // The session of the row, or of the lapsed agent's record where no row stands, holds account state and this
        // request carries no conversation, so the request follows the pin as a token count does: it reads no credit, no
        // move rule runs for it, and where the pin's account cannot serve it, it is placed for itself and writes no
        // pin. Read off the row whatever `found` names it, so a row whose account left the pool binds as a live one
        // does, and off a row that idled out or a record while the snapshot carries the account that holds the state
        // and the pin's last use lies inside `LAPSED_AGENT_MS`, since with that holder gone or past that age nothing is
        // left to keep the row or the record for.
        let mut follows_bound = false;
        // The row's account stands among the request's candidates, which step 3 reads for a request bound by web search
        // results or advisor results alone.
        let mut serves = false;
        // The account and the incarnation that hold the session's state once its pin expired for idleness, a client
        // error released it or a failover took it, while the snapshot carries them and the pin's last use lies inside
        // `LAPSED_AGENT_MS`: the row's that idled out, else the lapsed agent's record's, to which the bind ahead of
        // step 4 holds a request of the hold class.
        let mut lapsed_holder: Option<Holder> = None;
        // What a placement of a returning agent reads in place of a fresh session's figures while the pin's last use
        // lies inside `LAPSED_AGENT_MS`: the record that the purge, a release at a client error or a failover left
        // under the request's key, or the one a row idle past the TTL stands in for, since the same selection writes
        // the pin that carries the figures. An owned copy, since the booking and the pin's write borrow the state
        // mutably. A token count, a probe and a request that follows a bound row or record place no pin, so they read
        // neither. The second member says the state holds it as a record, which the pin's write takes.
        let mut lapsed: Option<(LapsedAgentRow, bool)> = None;
        let reads_lapsed = !(request.count || request.probe.is_some());
        if let Some(session) = session {
            let key = request.pin_key();
            // A slot wait ends at the admission, the request's dispatch, which the relay names as the cap hold's end,
            // so the wait never lands in the pin's next gap.
            if let Some(until) = request
                .holds
                .iter()
                .filter(|hold| hold.reason == HoldReason::Cap)
                .filter_map(|hold| hold.until)
                .max()
            {
                state.pace_held_until(&key, until);
            }
            let own_row = state.pin(&key).cloned();
            // A turn after one on another of the session's models follows that turn's landing, which the own key's row
            // does not know. An auxiliary call keeps the own key's read, and the reader leaves out the pins only such
            // calls use, so an auxiliary call on another model is never a turn's previous landing. A failover's landing
            // finds no own row, since the failover took it, so the row it took stands in for it: an older row of
            // another model must not hide the failover's source.
            if !placed_auxiliary_only(request) {
                let own_stamp = own_row
                    .as_ref()
                    .or(request.failed_over.as_ref().map(|f| &f.row))
                    .map(|p| (p.last_used_at, p.created_at));
                previous_account = state
                    .session_latest_pin(
                        &request.key_id,
                        session,
                        &request.agent_id,
                        &request.canonical_model,
                    )
                    .filter(|latest| {
                        own_stamp
                            .is_none_or(|stamp| (latest.last_used_at, latest.created_at) > stamp)
                    })
                    .map(|latest| latest.account_id.clone());
            }
            if let Some(mut current) = own_row {
                // Whatever `found` names the row, it says where the session's previous request landed, which the
                // placement compares against, unless a turn on another of the session's models landed since.
                previous_account.get_or_insert_with(|| current.account_id.clone());
                serves = request
                    .candidates
                    .iter()
                    .any(|c| c.account_id == current.account_id);
                let idle = !within_ttl(ttl_ms, current.last_used_at, request.now);
                // Past this age the purge would hold no record of the row, so the selection reads none either and
                // places the session fresh.
                let keeps_record = within_ttl(LAPSED_AGENT_MS, current.last_used_at, request.now);
                let held = keeps_record
                    && snapshot
                        .holder(&current.account_id, current.incarnation)
                        .is_some();
                follows_bound =
                    current.account_bound() && !carries_conversation(request) && (!idle || held);
                let found = if idle {
                    Found::ExpiredIdle
                } else if !serves && request.portability.is_portable() {
                    Found::LeftPool
                } else {
                    Found::Live
                };
                let mut marked = found == Found::Live && state.shed_marked(&key);
                // A live marked pin loses its mark here, ahead of the move rules, so the record's pin block below and
                // the renewal at steps 3 and 5 read the cleared row: released when its pool turned the shedding off,
                // which no projection can undo, so the switch is read before the heal check, else healed when its
                // trigger reads gone.
                if marked {
                    let cleared_as = if !load_shedding(pool) {
                        Some(("released", None))
                    } else {
                        healed(state, snapshot, pool, &current, request.now)
                            .map(|heal| ("healed", Some(heal)))
                    };
                    if let Some((reason, heal)) = cleared_as {
                        if let Some(cleared) = state.clear_mark(&key) {
                            rec.mark_cleared = current
                                .mark
                                .as_ref()
                                .map(|mark| mark_cleared_of(mark, reason, heal.as_ref()));
                            writes.push(StateWrite::UpsertPin(cleared.clone()));
                            current = cleared;
                            marked = false;
                        }
                    }
                }
                // Judged for every row, though only a live pin's verdict reaches the record below and the rules of
                // steps 3, 4 and 5: a row that idled out or left its pool never gets one.
                let judged = warmth_of(&current, request, affinity);
                row_size = handed_row(&current, request, judged.1)
                    .map(|handed| (current.account_id.clone(), handed));
                // The row's own key, never `key`: the pace and the head mark read a key as the row spells it.
                let current_key = current.key();
                // A turn of a held class folds its arrival into the pin's cycle under the live row's key, which a move
                // and a failover's landing write their row under again. A request carrying a hold, whatever held it, is
                // a second selection whose arrival the first folded, and its gap of zero would drag the cycle toward
                // zero.
                if found == Found::Live
                    && slowable(
                        request,
                        snapshot.account(&current.account_id).map(|a| a.kind),
                    )
                    && request.holds.is_empty()
                {
                    state.fold_pace(&current_key, request.received_at, burn_average_ms(pool));
                } else if found == Found::Live
                    && request
                        .holds
                        .last()
                        .is_some_and(|hold| hold.reason == HoldReason::Rewrite)
                {
                    // The head released the wait where it came, not at the bound, so the dispatch is this selection's
                    // instant and the pin's next gap is measured from it.
                    state.pace_held_until(&current_key, request.now);
                }
                rec.pin = Some(pin_facts(
                    found.as_str(),
                    Some(&current),
                    marked,
                    request.now,
                    state.pin_pace(&current_key),
                ));
                if found == Found::ExpiredIdle {
                    if held {
                        lapsed_holder = Some(Holder {
                            account_id: current.account_id.clone(),
                            incarnation: current.incarnation,
                        });
                    }
                    if keeps_record && reads_lapsed && !follows_bound {
                        lapsed = Some((state.lapsed_record_of(pool, &current, request.now), false));
                    }
                }
                own = match found {
                    Found::Live => Own::Live(LivePin {
                        row: current,
                        key: current_key,
                        warmth: judged,
                    }),
                    Found::ExpiredIdle if !keeps_record => Own::Outlived(key.clone()),
                    // The row stands until the placement replaces it: that placement may be held for a slot first, and
                    // the selection after the wait reads the account the session left from this row.
                    Found::ExpiredIdle | Found::LeftPool => Own::Stale(key.clone()),
                };
            } else {
                rec.pin = Some(pin_facts(
                    "none",
                    None,
                    false,
                    request.now,
                    state.pin_pace(&key),
                ));
                let record = lapsed_record(state, &key, request.key_generation, request.now);
                if let Some(kept) = record {
                    let held = snapshot
                        .holder(&kept.account_id, kept.incarnation)
                        .is_some();
                    follows_bound = kept.account_bound() && !carries_conversation(request) && held;
                    if held {
                        lapsed_holder = Some(Holder {
                            account_id: kept.account_id.clone(),
                            incarnation: kept.incarnation,
                        });
                    }
                }
                if reads_lapsed && !follows_bound {
                    lapsed = record.map(|kept| (kept.clone(), true));
                }
            }
            own_key = Some(key);
        }

        let live = own.live();
        match rec.pin.as_mut() {
            Some(facts) => {
                if let Some((verdict, cause)) = live.map(|live| live.warmth) {
                    facts.warmth = Some(verdict.as_str());
                    facts.warmth_cause = Some(cause.as_str());
                }
                let line = pin_line(facts);
                rec.step("pin", if live.is_some() { "match" } else { "none" }, line);
            }
            None => {
                // Only a request filtered off pinning reaches here, so the reason was set above.
                let reason = rec.pin_reason.unwrap_or("pinning_off");
                rec.step("pin", "none", vec![Fact::text("reason", reason)]);
            }
        }
        let step = PinStep {
            follows_bound,
            lapsed,
            lapsed_holder,
            own_key,
            pinned_account: live.map(|live| live.row.account_id.clone()),
            previous_account,
            row_size,
            serves,
        };
        (step, own)
    }

    /// Step 2: the eligible set and the obstacle of everything outside it, each kept with its account id for the
    /// release event and the trace.
    fn eligible_set(&mut self, pin_step: &PinStep, own: &Own) -> Eligible<'a> {
        let Walk {
            snapshot,
            pool,
            request,
            window,
            draw,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let mut standing = Vec::with_capacity(request.candidates.len());
        // Where step 1 left no live pin under the request's own key (no row, or one idle past the TTL or left behind
        // by its pool), the record's Pace figures are a placement's and leave the row out as `choose` does. A live
        // pin's renewal reads the row as every read other than a placement's own does.
        let placing_own = pin_step.own_key.as_ref().filter(|_| own.live().is_none());
        // A request that reads the lines writes their closes, here ahead of each reader of `closed_at`, so each reader
        // of this selection reads one hold. A standing read, the projection and the probe holds write none and read
        // the closes as the last such selection left them. Nothing behind this loop writes what `closed_at` reads
        // ahead of the booking, so each candidate's close is read once, right behind its note, and each reader takes
        // it from `closes`.
        let mut closes: Vec<(&'a str, Option<Closed>)> = Vec::new();
        if draw == Draw::Lines {
            for candidate in &request.candidates {
                let account_id = candidate.account_id.as_str();
                note_lines(state, snapshot, pool, account_id, window, request.now);
                let closed = closed_at(state, snapshot, pool, account_id, window, request.now);
                closes.push((account_id, closed));
            }
        }
        let mut eligible = Eligible {
            set: Vec::new(),
            obstacles: Vec::new(),
            closes,
        };
        for candidate in &request.candidates {
            let blocking = state.blocking_cooldown(
                &candidate.account_id,
                &request.canonical_model,
                request.now,
                request.fast,
            );
            let found = obstacle(
                state,
                snapshot,
                pool,
                &candidate.account_id,
                blocking,
                &request.attempted,
                Some(Priced::of(request)),
                request.now,
                request.fallback_ms,
            );
            let (facts, limit) = candidate_facts(
                state,
                snapshot,
                pool,
                request,
                candidate,
                window,
                blocking,
                found.as_ref(),
                eligible.closed_of(&candidate.account_id),
                placing_own,
            );
            rec.candidates.push(facts);
            rec.horizon_bounds.push(limit);
            standing.push(
                Fact::text(
                    "standing",
                    found.as_ref().map_or("eligible", Obstacle::name),
                )
                .about(&candidate.account_id),
            );
            match found {
                None => eligible.set.push(candidate),
                Some(o) => eligible.obstacles.push((candidate.account_id.clone(), o)),
            }
        }
        rec.step(
            "eligible",
            if eligible.set.is_empty() {
                "none"
            } else {
                "match"
            },
            standing,
        );
        eligible
    }

    /// The reads that direct a request ahead of the moves and the strategy.
    fn directed_of<'p>(
        &mut self,
        pin_step: &'p PinStep,
        own: &Own,
        eligible: &Eligible<'a>,
        turn: Option<&JudgedTurn>,
    ) -> Directed<'a, 'p> {
        let Walk {
            snapshot,
            pool,
            request,
            window,
            ..
        } = *self;
        let state = &*self.state;
        let rec = &mut *self.rec;
        // A request of the hold class whose session's pin expired for idleness, was released at a client error or was
        // taken by a failover stays bound to the account that holds the state it references, for as long as the idle
        // row or the lapsed agent's record stands, the pin's last use lies inside `LAPSED_AGENT_MS` and the snapshot
        // carries that holder: no measure shows a second account resolving a file or a container, so no other is tried.
        // `bound_to` is that account's candidate in the eligible set. An account outside it fences the request ahead of
        // step 4, and so does one in it that `spent_fence` refuses for its allowance.
        let bound = pin_step
            .lapsed_holder
            .as_ref()
            .filter(|_| request.portability == Portability::Hold)
            .map(|holder| holder.account_id.as_str());
        let bound_to = bound.and_then(|account_id| candidate_in(&eligible.set, account_id));
        let credit_unread =
            pin_step.follows(request).is_some() || !request.portability.is_portable();
        // A fallback credit token is good on the organization that issued it alone, so the body carrying one goes to
        // that account ahead of the moves and the strategy, which would place it where the upstream refuses the token.
        // The client's classifier call goes ahead of the strategy the same way, to the account its judged turn ended
        // on, where the upstream keeps it free, else to the account that turn's pin stands on now. A request of the
        // hold class reads no credit and a classifier call holds no session, so neither meets the bind above.
        let credit = credit_candidate(
            request,
            credit_unread,
            &eligible.set,
            own.live().map(|live| live.row.account_id.as_str()),
            state,
            pool,
        );
        let judged = judged_candidate(state, snapshot, pool, request, turn, &eligible.set, window);
        let directed = bound_to
            .map(|c| (c, BOUND_REASON))
            .or(credit.map(|c| (c, CREDIT_REASON)))
            .or(judged.map(|(c, _)| (c, JUDGED_REASON)));
        rec.directed = directed.map(|(_, reason)| reason);
        if let Some(c) = credit {
            rec.directed_placed(&c.account_id, request.classifier);
        }
        if request.classifier {
            rec.direction = match (credit, judged) {
                (Some(_), _) => None,
                (None, Some((_, direction))) => Some(direction),
                (None, None) => Some(PLACED_DIRECTION),
            };
        }
        Directed {
            bound,
            bound_to,
            to: directed,
        }
    }

    /// A probe warms the pin it was sent for, so it never creates a pin or moves one onto a member no request asked
    /// for: a probe that finds no live pin, or a pinned member that cannot serve while a sibling could take it, answers
    /// that standing and places nothing. The keepalive reads the obstacle's name off the answer.
    fn probe_answer(&mut self, own: &Own, eligible: &Eligible<'a>) -> ControlFlow<SelectResult> {
        let request = self.request;
        let rec = &mut *self.rec;
        let Some(holder) = &request.probe else {
            return ControlFlow::Continue(());
        };
        let answered = |rec: &mut Recorder, facts: Vec<Fact>, exhaustion: Exhaustion| {
            rec.step("probe", "answered", facts);
            SelectResult::Exhausted(exhaustion)
        };
        let Some(LivePin { row: current, .. }) = own.live() else {
            let obstacle = PinnedObstacle::NoPin;
            return ControlFlow::Break(answered(
                rec,
                vec![Fact::text("obstacle", obstacle.as_str())],
                Exhaustion::Pinned { obstacle },
            ));
        };
        // The gate read the pin a moment before this selection, so a request that moved it since meets the probe
        // here: on another holder the probe would write its whole prompt cold.
        if holder.account_id != current.account_id || holder.incarnation != current.incarnation {
            let obstacle = PinnedObstacle::PinMoved;
            return ControlFlow::Break(answered(
                rec,
                vec![Fact::text("obstacle", obstacle.as_str())],
                Exhaustion::Pinned { obstacle },
            ));
        }
        let mut facts = Vec::new();
        let pinned = eligible
            .obstacles
            .iter()
            .find(|(id, _)| id == &current.account_id);
        let tried = request.attempted.contains(&current.account_id);
        if let Some((_, o)) = pinned {
            facts.push(Fact::text("obstacle", o.name()));
        }
        facts.push(Fact::bool("tried", tried));
        // Every obstacle is named, so one added later fails to build here until it is given its answer to a probe.
        let standing = match pinned.map(|(_, o)| o) {
            // The window names the obstacle for the relay, which renders it on the wire as the overage claim.
            Some(Obstacle::Budget { until, .. }) => {
                let exhaustion = Exhaustion::Timed {
                    deadline: *until,
                    window: BUDGET_WINDOW.into(),
                };
                return ControlFlow::Break(answered(rec, facts, exhaustion));
            }
            // No wait clears these, so they answer untimed whatever the siblings hold, and the next real request
            // moves the pin if it must. With the member's spend unknown no deadline dates the answer.
            Some(Obstacle::BudgetUnknown) => Some(PinnedObstacle::BudgetUnknown),
            Some(Obstacle::Ended) => Some(PinnedObstacle::SubscriptionEnded),
            Some(Obstacle::Paused) => Some(PinnedObstacle::Operator),
            // With no sibling to take the probe no pin could move, so the pool's own exhaustion is the truer answer,
            // a cooldown's deadline among it.
            Some(_) if eligible.set.is_empty() => None,
            // A member this probe tried whose state moved since, as when the attempt's own mark reached the snapshot
            // before this selection, is still the member the probe tried.
            Some(Obstacle::Unready) if tried => Some(PinnedObstacle::Attempted),
            Some(Obstacle::Attempted) => Some(PinnedObstacle::Attempted),
            Some(Obstacle::Cooldown { until, .. }) => {
                Some(PinnedObstacle::Cooldown { until: *until })
            }
            Some(Obstacle::Credits { .. }) => Some(PinnedObstacle::Credits),
            Some(Obstacle::Deleted | Obstacle::Unready) => Some(PinnedObstacle::Operator),
            Some(Obstacle::Overage { until }) => Some(PinnedObstacle::Overage { until: *until }),
            Some(Obstacle::Spent { until, .. }) => Some(PinnedObstacle::Spent { until: *until }),
            // A probe passes each line, so no line stands against its pinned member.
            Some(Obstacle::Line { .. }) => None,
            None => None,
        };
        if let Some(obstacle) = standing {
            let exhaustion = Exhaustion::Pinned { obstacle };
            return ControlFlow::Break(answered(rec, facts, exhaustion));
        }
        rec.step("probe", "passed", facts);
        ControlFlow::Continue(())
    }

    /// Step 3: a non-portable request is bound to the live pin it holds and renews it where its account can serve, but
    /// a request that `spent_fence` refuses for that account's allowance or at a line gets that answer, and a request
    /// bound by web search results or advisor results alone on an account that a line closes goes on with the pin to
    /// step 4. Where that account cannot serve, a request of the hold class gets the account's own answer, and a
    /// request bound by web search results or advisor results alone waits for it only where the wait ends while the pin
    /// still stands, else it goes on as a portable request with that pin does. The client's classifier call holds no
    /// pin, so it goes where the direction that `directed_of` read or the placement sends it.
    fn bound_request(
        &mut self,
        pin_step: &PinStep,
        mut own: Own,
        eligible: &Eligible<'a>,
        directed: &Directed<'a, '_>,
    ) -> ControlFlow<SelectResult, Own> {
        let Walk {
            snapshot,
            pool,
            request,
            ttl_ms,
            window,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let mut handed_on = false;
        if let (
            false,
            Some(
                live @ LivePin {
                    row: current,
                    key: current_key,
                    ..
                },
            ),
        ) = (request.portability.is_portable(), own.live())
        {
            if let Some(candidate) = candidate_in(&eligible.set, &current.account_id) {
                let pinned_close = eligible.closed_of(&current.account_id);
                // Ahead of the read below, which writes the account's entry, so a refused turn writes no entry of the
                // account.
                if let Some(exhaustion) = spent_fence(
                    state,
                    snapshot,
                    pool,
                    request,
                    &current.account_id,
                    window,
                    pinned_close,
                    rec,
                ) {
                    return ControlFlow::Break(SelectResult::Exhausted(exhaustion));
                }
                // A request bound by web search results or advisor results alone on an account that a line closes to it
                // goes on to the spent rule with its pin, as one whose account cannot serve goes on below, so it can
                // move at the price of its results. A request that reads no line renews: a fast one handed on would
                // meet the drain and shed rules, which skip a count, a probe and a bound follower alone.
                let closed = request.portability == Portability::Release
                    && pool.shedding.migrate_when_spent
                    && pinned_close.is_some();
                if !closed {
                    // As at step 4, a count, a probe and a request that follows a bound pin read nothing, since the
                    // read writes the account's entry and can open its slowed span.
                    if pin_step.follows(request).is_none() {
                        rec.slow_down =
                            slow_down_read(state, snapshot, pool, &current.account_id, request.now);
                    }
                    // Step 1 read the pace before the read above could drop its deadline at a passed reset.
                    rec.restamp_slow_down(state, current_key, request.now);
                    if let Some(hold) =
                        renewal_hold(state, snapshot, pool, request, current, current_key, rec)
                    {
                        return ControlFlow::Break(SelectResult::Held(hold));
                    }
                    rec.step("bound", "renewed", vec![account_fact(&current.account_id)]);
                    return ControlFlow::Break(SelectResult::Selected(self.renew(
                        live,
                        candidate,
                        pin_step.previous_account.as_deref(),
                    )));
                }
                rec.step("bound", "passed", vec![account_fact(&current.account_id)]);
            } else {
                let obstacle = own_obstacle(state, snapshot, pool, request, &current.account_id);
                // An account that the request's candidates no longer hold serves no request of this key when its
                // cooldown ends, so its absence is an obstacle with no end, whatever `obstacle_on` reads for the
                // account itself.
                let end = if pin_step.serves {
                    obstacle.as_ref().and_then(Obstacle::until)
                } else {
                    None
                };
                let expires_at = current.last_used_at.saturating_add(ttl_ms);
                // A fenced request renews no pin, so a wait that reaches the pin's idle expiry ends in a free placement
                // anyway. A probe warms the pin that it was sent for, so it never leaves that pin's account.
                let waits = request.portability == Portability::Hold
                    || request.probe.is_some()
                    || end.is_some_and(|end| end < expires_at);
                if waits {
                    let exhaustion = fenced(request, &current.account_id, obstacle, rec);
                    return ControlFlow::Break(SelectResult::Exhausted(exhaustion));
                }
                let mut facts = vec![account_fact(&current.account_id)];
                facts.extend(end.map(|end| Fact::int("deadline", end).unit("time")));
                facts.push(Fact::int("expires_at", expires_at).unit("time"));
                rec.step("bound", "passed", facts);
                handed_on = !pin_step.serves;
            }
        }
        // A released pin whose account left the request's pool is handed on as step 1 hands on a portable request's row
        // that its pool left behind: no move rule runs for an account outside the pool, and the placement replaces the
        // row. The record keeps `live` on its pin step, since the pin was live when step 1 read it.
        if handed_on {
            own = pin_step.own_key.clone().map_or(Own::None, Own::Stale);
        }
        // Past the idle expiry, a release at a client error or a failover the account that holds the state answers for
        // a bound request as a live pin's account does above: with its own obstacle outside the eligible set, and with
        // the spent window's or the line's answer inside it where `spent_fence` refuses the request. The row or the
        // record stays, so the bind keeps its start at the pin's last use.
        if let Some(account_id) = directed.bound {
            let exhaustion = if directed.bound_to.is_none() {
                let obstacle = own_obstacle(state, snapshot, pool, request, account_id);
                Some(fenced(request, account_id, obstacle, rec))
            } else {
                let closed = eligible.closed_of(account_id);
                spent_fence(
                    state, snapshot, pool, request, account_id, window, closed, rec,
                )
            };
            if let Some(exhaustion) = exhaustion {
                return ControlFlow::Break(SelectResult::Exhausted(exhaustion));
            }
        }
        ControlFlow::Continue(own)
    }

    /// Step 4: the moves, for a portable request with a live pin and for a request bound by web search results or
    /// advisor results alone that step 3 sent on with its pin. A pin on an account past its saved end never reaches
    /// them: step 5 releases it as it releases a cooled account's. A token count follows its pin: it creates no pin
    /// (step 7), so a move it made would leave the session with none. A probe follows its pin too, so a rule that
    /// would move it, a standing mark's among them, waits for the session's next real request. So does a request that
    /// carries no conversation on the pin of a session that holds account state, since the session's next non-portable
    /// turn finds its references on the pin's account alone.
    fn move_pin(
        &mut self,
        pin_step: &PinStep,
        own: Own,
        eligible: &Eligible<'a>,
        directed: &Directed<'a, '_>,
    ) -> ControlFlow<SelectResult, Moves<'a>> {
        let Own::Live(LivePin {
            row: mut current,
            key: current_key,
            warmth,
        }) = own
        else {
            return ControlFlow::Continue(Moves::Kept(own));
        };
        let Walk {
            snapshot,
            pool,
            request,
            affinity,
            window,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let writes = &mut *self.writes;
        // The move rules, the booking and the row a move takes off read the session's thinking sums as this selection
        // writes them, so a compacted request prices no drop of blocks its prompt no longer holds.
        let as_written = |mut row: PinRow| {
            zero_written_sums(&mut row, request);
            row
        };
        current = as_written(current);
        let ended = subscription_ended(snapshot, &current.account_id, request.now);
        if let Some(reason) = pin_step
            .follows(request)
            .or_else(|| ended.then_some("subscription_ended"))
        {
            rules_not_run(rec, reason);
        } else if let Some((candidate, reason)) = directed.to {
            rules_not_run(rec, reason);
            if candidate.account_id == current.account_id {
                // The pin renews in place at step 5, which reads the account's pace as a pinned turn does.
                rec.slow_down =
                    slow_down_read(state, snapshot, pool, &current.account_id, request.now);
            } else {
                // Handed to the placement as a fired move hands its source, so the new row carries its burn and its
                // last prompt. No move reason names a credit, so the write reads `created`.
                take_off(state, current_key, &current, writes, rec);
                return ControlFlow::Continue(Moves::Moved(Moved {
                    row: current,
                    rule: None,
                }));
            }
        } else {
            // The account's pace, read and written once ahead of the rules, so the shed rule and the hold read one
            // figure.
            let slowed = slow_down_read(state, snapshot, pool, &current.account_id, request.now);
            let cold = !warm_on(&current, warmth.0, request.now);
            // The lane the pin carries once this request renews it: a request that leaves the pin alone stamps
            // none.
            let fast = if warmth.0 == Warmth::Untouched {
                lane_is_fast(&current.lane)
            } else {
                request.fast
            };
            let closed = eligible.closed_of(&current.account_id);
            let moved = move_of(
                state,
                snapshot,
                affinity,
                pool,
                request,
                &current,
                &current_key,
                &eligible.set,
                window,
                closed,
                cold,
                fast,
                slowed.as_ref(),
                rec,
            );
            // A round marks the state's rows, the request's own among them, so the row the renewal writes back or
            // the move takes off the account is read again with its mark.
            if rec.shed_round.is_some() {
                if let Some(fresh) = state.pin(&current_key).cloned() {
                    current = as_written(fresh);
                }
            }
            // Ahead of the move's own writes, so the store holds the marks before the pin write that spends one.
            if let Some(round) = rec.shed_round.as_ref() {
                writes.extend(round_write(state, pool, &current, request.now, round));
            }
            rec.slow_down = slowed;
            // A spent window about to reset holds the request on its own account: the hold books and writes
            // nothing, the relay waits to the later of the reset and the cooldown's end and selects again, and the
            // pin renews in place then.
            if let MoveVerdict::Wait {
                until,
                window: spent,
            } = moved
            {
                state.pace_held_until(&current_key, until);
                // The task reads the reset hold of the main agent's pins alone.
                if request.agent_id == MAIN_AGENT && carries_conversation(request) {
                    state.stand_reset_hold(
                        &current_key,
                        ResetHold {
                            request_id: request.request_id.clone(),
                            since: request.now,
                            until,
                            window: spent.to_string(),
                            holds: request.holds.len(),
                        },
                    );
                }
                let hold = hold_facts(
                    request,
                    &current.account_id,
                    HoldReason::Reset,
                    Some(until),
                    None,
                );
                return ControlFlow::Break(SelectResult::Held(hold));
            }
            // A hold is for a fresh placement: with every destination at its cap the move is not made, the pin
            // renews in place at step 5 while its account stays eligible (a cooled one is released there and the
            // request placed afresh), and the next request judges the move again.
            if let MoveVerdict::Move(reason, set, move_reads) = moved {
                let cap = pool.failover.in_flight_cap;
                let loads: Vec<u32> = set
                    .iter()
                    .map(|c| state.in_flight().account(&c.account_id))
                    .collect();
                // The verdict reads the counts the step prints, so a count that moves mid-selection cannot leave a
                // record that contradicts its own verdict.
                let open = loads.iter().any(|n| *n < cap);
                rec.step(
                    "cap_filter",
                    if open { "passed" } else { "dropped" },
                    set.iter()
                        .zip(&loads)
                        .map(|(c, n)| in_flight_fact(*n, cap).about(&c.account_id))
                        .collect(),
                );
                if open {
                    take_off(state, current_key, &current, writes, rec);
                    rec.rule = Some(reason);
                    rec.source = Some(current.account_id.clone());
                    rec.destinations = set.iter().map(|c| c.account_id.clone()).collect();
                    return ControlFlow::Continue(Moves::Moved(Moved {
                        row: current,
                        rule: Some((reason, set, move_reads)),
                    }));
                }
            }
        }
        ControlFlow::Continue(Moves::Kept(Own::Live(LivePin {
            row: current,
            key: current_key,
            warmth,
        })))
    }

    /// Step 5: a live pin whose account is eligible is renewed; stickiness wins over priority.
    /// A slowed pin waits before it renews. A pin whose account left the set takes the placement path of step 6,
    /// whatever deadline stands on it, and so does a pin on an account that a line refusing the request closes, with
    /// `migrate_when_spent` on. As a request that the upstream refuses at the wall is placed afresh, an open sibling
    /// that the spent rule's gate left out or found at its cap still takes it, and with none open step 6 answers the
    /// line. A request that a fallback credit directs to the pin's account passes the line, so its pin renews in place
    /// as at the wall.
    fn renew_live(
        &mut self,
        pin_step: &PinStep,
        moves: &Moves<'a>,
        eligible: &Eligible<'a>,
        directed: &Directed<'a, '_>,
    ) -> ControlFlow<SelectResult> {
        let Some(
            live @ LivePin {
                row: current,
                key: current_key,
                ..
            },
        ) = moves.own().and_then(Own::live)
        else {
            return ControlFlow::Continue(());
        };
        let Walk {
            snapshot,
            pool,
            request,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        // Step 1 read the pace before step 4's read could drop its deadline at a passed reset, so the record names the
        // deadline the pace holds once step 4 has read the account.
        rec.restamp_slow_down(state, current_key, request.now);
        let refused = directed.to.is_none()
            && eligible
                .closed_of(&current.account_id)
                .is_some_and(|closed| fences_bound(closed.line, pool, request));
        if let Some(candidate) =
            candidate_in(&eligible.set, &current.account_id).filter(|_| !refused)
        {
            if let Some(hold) =
                renewal_hold(state, snapshot, pool, request, current, current_key, rec)
            {
                return ControlFlow::Break(SelectResult::Held(hold));
            }
            return ControlFlow::Break(SelectResult::Selected(self.renew(
                live,
                candidate,
                pin_step.previous_account.as_deref(),
            )));
        }
        ControlFlow::Continue(())
    }

    /// Renews the pin and persists the request's verdict on it: a refreshing request stamps its refresh and its hashes,
    /// a cold one stamps both as well, since it rewrites the prefix it read cold, so the pin reads warm from that turn
    /// on while the request's own record reads the row as step 1 found it, and a foreign one leaves both alone. The
    /// stamp of a request that is no probe ends the keepalive's stop. Either verdict ends the pin's auxiliary-only
    /// state for a request that carries the conversation, and a cold helper call leaves it. A request that carries the
    /// conversation writes the bind through `stated_bind`, which keeps the start of a bind of the request's own class,
    /// and a count, a probe and an auxiliary call leave the bind. `previous_landing` is the account step 1 read the
    /// session's previous request landed on, which the selection names as `left` where it is another account than the
    /// pin's: a return to the pin after a turn elsewhere refers to a message the pin's account cannot find.
    fn renew(
        &mut self,
        live: &LivePin,
        candidate: &Candidate,
        previous_landing: Option<&str>,
    ) -> Selection {
        let Walk {
            snapshot,
            pool,
            request,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let LivePin {
            row: current,
            key,
            warmth: (verdict, cause),
        } = live;
        let (verdict, cause) = (*verdict, *cause);
        let (now, fallback_ms) = (request.now, request.fallback_ms);
        let refresh_stamped = verdict != Warmth::Untouched;
        // The stored row is `current` itself: a move and a credit placed elsewhere take it off the state, and neither
        // reaches a renewal.
        let renewed = state
            .pin_mut(key)
            .expect("a renewed pin is the row its selection read from the state");
        renewed.last_used_at = now;
        if carries_conversation(request) {
            renewed.bind = stated_bind(request, renewed.bind.as_ref());
        }
        if refresh_stamped {
            // The cold turn rewrites the prefix, so the entry is alive from it on. The request's own record reads the
            // row as step 1 found it.
            renewed.last_refresh_at = now;
            // A probe in flight at the tick of a stop lands behind the stop, and the entry it warms then expires under
            // it.
            if request.probe.is_none() {
                renewed.keepalive_stopped = false;
            }
            // A helper call that reads cold still leaves the conversation to the pin's first turn.
            if verdict == Warmth::Refresh || carries_conversation(request) {
                renewed.auxiliary_only = false;
            }
            renewed.lane.clone_from(&request.lane);
            renewed.effort.clone_from(&request.effort);
            stamp_hashes(renewed, request);
        }
        // A probe replays another request's headers and body, so the row keeps the entrypoint its own requests stamped.
        if request.probe.is_none() {
            renewed.entrypoint.clone_from(&request.entrypoint);
        }
        zero_written_sums(renewed, request);
        // Cleared behind the zeroing above, which reads the mark.
        if confirms_compaction(renewed, request) {
            renewed.compacted = false;
        }
        let renewed = renewed.clone();
        // Raised inside the closure, so a request that leaves the pin alone raises no count.
        let handed = pin_ref(&renewed, refresh_stamped.then(|| state.raise_stamp(key)));
        rec.renewal = Some(Renewal {
            cold: !warm_on(current, verdict, now),
            cause: cause.as_str(),
            epoch: current.epoch,
        });
        rec.step(
            "renew",
            "renewed",
            vec![
                account_fact(&current.account_id),
                Fact::text("lane", handed.lane.as_str()),
                Fact::bool("refresh_stamped", refresh_stamped),
                Fact::bool("hashes_stamped", refresh_stamped),
            ],
        );
        rec.pin_written = Some(PinWritten {
            action: "renewed",
            epoch: current.epoch,
            lane: handed.lane.clone(),
            refresh_stamped,
            hashes_stamped: refresh_stamped,
        });
        state.mark_renewed(key);
        self.writes.push(StateWrite::UpsertPin(renewed));
        let row_handed = handed_row(current, request, cause);
        Selection {
            account: selected_row(snapshot, &current.account_id),
            upstream_model: candidate.upstream_model.clone(),
            pin: Some(handed),
            migrated: None,
            in_overage: state.in_overage(&current.account_id, now, fallback_ms),
            usage_based: snapshot.usage_based(&current.account_id),
            shared_windows: shared_windows(state, &current.account_id),
            trace: SelectionTrace {
                strategy: pool.strategy.as_str(),
                renewed: true,
                cohort_hold: cohort_hold(&request.holds),
                ..SelectionTrace::default()
            },
            pool_id: pool.id.clone(),
            left: previous_landing
                .filter(|account| *account != current.account_id)
                .map(String::from),
            judged: None,
            previous_row: row_handed,
        }
    }

    /// Step 6: a standard request for a model with its own window needs allowance left in it and in both shared
    /// windows. A request sent fast draws usage credits and no plan window, so the spent partition passes it whole and
    /// hands the tier no spent account. The cap bounds a fresh placement, `no_fit` prefers the accounts the request
    /// fits to every horizon, and the wind-down prefers accounts that can take a fresh session. Each preference falls
    /// through to the wider set it narrowed when it would otherwise empty the selection, and every candidate a
    /// partition drops joins the trace under that partition's name.
    fn narrow_set(
        &mut self,
        pin_step: &PinStep,
        moves: &Moves<'a>,
        eligible: &Eligible<'a>,
    ) -> Narrowed<'a> {
        let Walk {
            snapshot,
            pool,
            request,
            affinity,
            window,
            draw,
            ..
        } = *self;
        let state = &*self.state;
        let rec = &mut *self.rec;
        let PinStep { lapsed, .. } = pin_step;
        let own = moves.own();
        let moving = moves.row();
        let rule = moves.rule();
        let mut selection_set: Vec<&'a Candidate> =
            rule.map_or(&eligible.set, |(_, set, _)| set).clone();
        let mut reads: Vec<(String, FitRead)> = Vec::new();
        let mut skipped: Vec<Skipped> = Vec::new();
        // A dated deadline for the accounts the model-window partition and a refusing line's partition pass over, kept
        // apart from `skipped`: it answers `exhaustion_of` when nothing is left to choose from, but every dropped
        // candidate joins the trace under its partition's word whether or not its reading names a reset, so the
        // deadline never doubles as its own trace label.
        let mut spent_deadlines: Vec<(String, Obstacle)> = Vec::new();
        // Under `allow`, the spent candidates kept on extra usage: `choose` orders them behind every plan-funded one.
        let mut spent_model: Vec<String> = Vec::new();
        // The candidates placement may choose among, before any of step 6's own partitions: judged on the account
        // itself, never on whether a preference below narrowed the wider set around it.
        let allowed: Vec<&'a Candidate> = selection_set.clone();
        // The allowance and fit reads, each by account, which the placement's rungs start from rather than reading the
        // same state again. The spent partition reads every allowance of a standard request off `seven_day`, so the
        // build runs there alone. The fit's ladder reads the allowance on each rung ahead of the last, and reads
        // one the build left out on demand.
        let reads_allowance = window != SEVEN_DAY && !request.fast;
        let allowances: Vec<(&'a str, bool)> = if reads_allowance {
            selection_set
                .iter()
                .copied()
                .map(|c| {
                    let holds =
                        holds_allowance(state, snapshot, &c.account_id, window, request.now);
                    (c.account_id.as_str(), holds)
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut verdicts: Vec<(&'a str, FitWord)> = Vec::new();
        let mut partitions = Vec::with_capacity(6);
        if reads_allowance {
            let mut left: Vec<&Candidate> = Vec::new();
            for (c, &(_, holds)) in selection_set.iter().copied().zip(&allowances) {
                if holds {
                    left.push(c);
                    continue;
                }
                // An account that a refusing line closes too is dropped here alone, since `overage_funds` keeps it out,
                // with its one obstacle in place of the spent one.
                let refused = eligible
                    .closed_of(&c.account_id)
                    .filter(|closed| refuses(closed.line, pool, request));
                let held = closed_obstacle(
                    state,
                    snapshot,
                    &c.account_id,
                    window,
                    refused.as_ref(),
                    request.now,
                );
                if let Some(held) = held {
                    spent_deadlines.push((c.account_id.clone(), held));
                }
                if overage_funds(
                    state,
                    snapshot,
                    pool,
                    &c.account_id,
                    window,
                    draw,
                    request.now,
                ) {
                    spent_model.push(c.account_id.clone());
                    left.push(c);
                }
            }
            partitions.push(keep_only(
                &mut selection_set,
                &mut skipped,
                left,
                "spent",
                rec,
            ));
            // The tier `choose` orders a member by reads the partition's extra-usage list, which step 2 could not
            // know yet.
            for c in &selection_set {
                let tier = tier_of(
                    state,
                    snapshot,
                    pool,
                    c,
                    &spent_model,
                    request.now,
                    request.fallback_ms,
                );
                if let Some(member) = rec.candidate_mut(&c.account_id) {
                    member.tier = tier;
                }
            }
        } else {
            partitions.push(Fact::text("spent", "off"));
        }
        // Each line passes each account it closes to the request over, under `spent` where the account holds no
        // allowance and under the line's word otherwise. A steering line falls through where it would empty the
        // selection, so the strategy then picks among the closed accounts, and a refusing line drops its accounts as a
        // bound, each with its one obstacle, so where it leaves no account the selection answers the line. A member it
        // passes over keeps that word as its fit, with no runway, and one it let through stands on the fit ladder's
        // last rung alone. `closed_at` names one line per account, so an account at both lines meets the ceiling line's
        // partition alone.
        let mut closed_words: Vec<(&str, FitWord)> = Vec::new();
        for (line, binds) in [
            (Line::Ceiling, ceiling_line(pool)),
            (Line::Fable, fable_line(pool, window)),
        ] {
            if draw != Draw::Lines || !binds {
                partitions.push(Fact::text(line.as_str(), "off"));
                continue;
            }
            let refusing = refuses(line, pool, request);
            let mut open: Vec<&Candidate> = Vec::new();
            for c in selection_set.iter().copied() {
                let Some(closed) = eligible
                    .closed_of(&c.account_id)
                    .filter(|closed| closed.line == line)
                else {
                    open.push(c);
                    continue;
                };
                let holds = read_of(&allowances, &c.account_id).unwrap_or_else(|| {
                    holds_allowance(state, snapshot, &c.account_id, window, request.now)
                });
                closed_words.push((c.account_id.as_str(), closed_word(line, holds)));
                if refusing {
                    let held = closed_obstacle(
                        state,
                        snapshot,
                        &c.account_id,
                        window,
                        Some(&closed),
                        request.now,
                    );
                    if let Some(held) = held {
                        spent_deadlines.push((c.account_id.clone(), held));
                    }
                }
            }
            let from = skipped.len();
            partitions.push(if refusing {
                keep_only(&mut selection_set, &mut skipped, open, line.as_str(), rec)
            } else {
                narrow(&mut selection_set, &mut skipped, open, line.as_str(), rec)
            });
            for entry in &mut skipped[from..] {
                let word = read_of(&closed_words, &entry.account_id)
                    .expect("the partition passes over a closed account alone")
                    .as_str();
                entry.obstacle = word;
                if let Some(member) = rec.candidate_mut(&entry.account_id) {
                    member.partition = Some(word);
                    member.fit = Some(word);
                    member.runway_ms = None;
                    member.binding = None;
                }
            }
        }
        // An account at its cap takes no fresh placement: a bound rather than a preference, so it runs ahead of the
        // preferences below and a free account the fit would pass over still takes the request. With every
        // account that could serve at its cap the request is held for a slot; the set is left whole so the answer
        // names the account the strategy would have chosen. A pinned request never gets here: step 5 renewed it.
        // A token count is bound to no cap: it occupies no slot (the task charges none for it), so the cap it would
        // be held for is one it never fills. It keeps the whole set and lands where its pin or the strategy says.
        let free: Vec<&Candidate> = selection_set
            .iter()
            .copied()
            .filter(|c| request.count || under_cap(state, pool, &c.account_id))
            .collect();
        let held = free.is_empty();
        let at_cap = if held && !selection_set.is_empty() {
            Fact::text("at_cap", "held")
        } else {
            narrow(&mut selection_set, &mut skipped, free, "at_cap", rec)
        };
        partitions.push(at_cap);
        // The fit is a preference, not a refusal: with no account fitting the request goes where the strategy picks
        // rather than answering exhausted while capacity remains. A move's destinations are the set its rule's gate
        // ordered, read with the moving pin already, so they stay as the gate left them with the gate's reads. Every
        // other landing reads each candidate with the fresh figures, where one inside the wind-down never fits, and
        // walks one ladder whose rung is the `ladder` fact: the fitting candidates, else the `rewrite_only` ones with
        // the longest runway to the ceiling, else the `least_bad` ones with the longest runway to 1.0, else the ones
        // inside their wind-down, else the whole set. `longest` reads across priorities, so a lower priority with the
        // longer runway takes the landing. Each rung ahead of the last takes only a member with allowance. One with
        // none left stands on the last rung, where the whole set stands rather than an exhaustion on the router's own
        // estimate. The partition keeps the read of each candidate on the first rung, which breaks the strategy's tie
        // for a failed-over request.
        let mut ladder = None;
        // A token count touches no cache, so it creates no pin: a pin it left on an account at its cap would carry the
        // agent's next message past the cap, since a renewal never reads it. A request that follows a bound row, live
        // or idle past the TTL, or a bound record creates none either, so the row or the record stays for the session's
        // next turn that references the state.
        let creates = !request.count && !pin_step.follows_bound;
        // A placement that writes the session's pin over a row that was released off its account or left behind by its
        // pool moves the session as a failover's landing does. The first of the two is the live pin of an account that
        // the pool still lists, whose burn is the session's own, and a row whose account left the pool was handed on to
        // `Own::Stale` by step 1 or step 3. A row idle past the TTL expired, so its placement reads the agent's record
        // in an earlier arm of `figures_of`, or a fresh session's figures once its last use lies past
        // `LAPSED_AGENT_MS`, and a request that creates no pin replaces no row and keeps a fresh session's figures.
        let replaces_row = creates && matches!(own, Some(Own::Live(_) | Own::Stale(_)));
        // Built once for the fit below, the placement's rung 4 and the booking, since nothing between them changes a
        // pin. A move and a failover's landing price their own row, and so does a placement over a live pin on an
        // account that the pool still lists. A returning agent whose record kept a burn prices that burn. So only a
        // returning agent whose record kept none, a fresh session and a placement over a row that its pool left behind
        // read it.
        let prior = match (moving, &request.failed_over, lapsed) {
            (None, None, None) if replaces_row && own.and_then(Own::live).is_some() => Vec::new(),
            (None, None, Some((kept, _))) if kept_burn(kept) => Vec::new(),
            (None, None, _) => fresh_prior(state, snapshot, pool, request.now),
            _ => Vec::new(),
        };
        let figures = figures_of(request, pin_step, moves, &prior, replaces_row);
        let ctx = ReadContext::new(state, snapshot, affinity);
        let fitting: Vec<&Candidate> = if moving.is_some() {
            selection_set.clone()
        } else {
            let mut fitting = Vec::with_capacity(selection_set.len());
            let mut rewrite_only: Vec<(&Candidate, FitRead)> = Vec::new();
            let mut least_bad: Vec<(&Candidate, FitRead)> = Vec::new();
            let mut ending: Vec<&Candidate> = Vec::new();
            for c in selection_set.iter().copied() {
                let read = fit_of(
                    ctx,
                    pool,
                    request,
                    figures,
                    &c.account_id,
                    &[],
                    request.now,
                    Judge::Placement,
                    pin_step.own_key.as_ref(),
                );
                // Each rung ahead of the last takes only a member with allowance, so the row of one without it reads
                // `spent` with no runway toward the rung it was refused. The verdict alone does not tell, since a
                // member without a priced tier reads `fits` with a spent window too. A `least_bad` row states the
                // runway to 1.0, the one its rung ranks by. A member that a line's partition let through takes no rung
                // at all, and its row reads the partition's word for it.
                let closed = read_of(&closed_words, &c.account_id);
                let no_allowance = !read_of(&allowances, &c.account_id).unwrap_or_else(|| {
                    draw == Draw::Credits
                        || (holds_allowance(
                            ctx.state,
                            ctx.snapshot,
                            &c.account_id,
                            window,
                            request.now,
                        ) && eligible.closed_of(&c.account_id).is_none())
                });
                let (fit, runway_ms, binding) = if let Some(word) = closed {
                    (word, None, None)
                } else if no_allowance {
                    (FitWord::Spent, None, None)
                } else if read.verdict == FitWord::LeastBad {
                    (read.verdict, read.wall_shown_ms, read.wall_binding.clone())
                } else {
                    (read.verdict, read.runway_ms, read.binding.clone())
                };
                if let Some(member) = rec.candidate_mut(&c.account_id) {
                    member.runway_ms = runway_ms;
                    member.fit = Some(fit.as_str());
                    member.binding = binding;
                }
                verdicts.push((&c.account_id, read.verdict));
                match read.verdict {
                    _ if closed.is_some() || no_allowance => {}
                    FitWord::Fits => {
                        fitting.push(c);
                        reads.push((c.account_id.clone(), read));
                    }
                    FitWord::RewriteOnly => rewrite_only.push((c, read)),
                    FitWord::LeastBad => least_bad.push((c, read)),
                    FitWord::Ending => ending.push(c),
                    _ => {}
                }
            }
            fn longest_of<'a>(
                rung: &[(&'a Candidate, FitRead)],
                runway: impl Fn(&FitRead) -> Option<i64>,
            ) -> Vec<&'a Candidate> {
                let rung = rung.iter().map(|(c, read)| (*c, read)).collect();
                longest(rung, runway).into_iter().map(|(c, _)| c).collect()
            }
            let (rung, kept) = if !fitting.is_empty() {
                (FitWord::Fits.as_str(), fitting)
            } else if !rewrite_only.is_empty() {
                (
                    FitWord::RewriteOnly.as_str(),
                    longest_of(&rewrite_only, |read| {
                        read.rung_runway_ms(FitWord::RewriteOnly)
                    }),
                )
            } else if !least_bad.is_empty() {
                (
                    FitWord::LeastBad.as_str(),
                    longest_of(&least_bad, |read| read.rung_runway_ms(FitWord::LeastBad)),
                )
            } else if !ending.is_empty() {
                (FitWord::Ending.as_str(), ending)
            } else {
                ("every", Vec::new())
            };
            // A walk over no member takes no rung, so its record names none.
            ladder = (!selection_set.is_empty()).then_some(rung);
            kept
        };
        partitions.push(narrow(
            &mut selection_set,
            &mut skipped,
            fitting,
            "no_fit",
            rec,
        ));
        if let Some(rung) = ladder {
            partitions.push(Fact::text("ladder", rung));
        }
        // A session should not start on an account about to end.
        let not_winding_down: Vec<&Candidate> = selection_set
            .iter()
            .copied()
            .filter(|c| !winding_down(ctx.snapshot, pool, &c.account_id, request.now))
            .collect();
        partitions.push(narrow(
            &mut selection_set,
            &mut skipped,
            not_winding_down,
            "winding_down",
            rec,
        ));
        rec.step(
            "partitions",
            if selection_set.is_empty() {
                "none"
            } else {
                "match"
            },
            partitions,
        );
        Narrowed {
            allowed,
            set: selection_set,
            skipped,
            spent_deadlines,
            spent_model,
            allowances,
            verdicts,
            reads,
            held,
            creates,
            replaces_row,
            prior,
        }
    }

    /// Step 6, behind the partitions: the account that the request lands on. A directed placement comes first, then
    /// the placement's rungs over `Narrowed::allowed`, then the strategy over the set that the partitions left. A walk
    /// with nothing to choose from answers the exhaustion, and one that the cap holds waits, unless its session already
    /// has a pin to land on.
    fn pick(
        &mut self,
        pin_step: &PinStep,
        moves: &Moves<'a>,
        eligible: &Eligible<'a>,
        directed: &Directed<'a, '_>,
        narrowed: &Narrowed<'a>,
        rng: &mut impl Rng,
    ) -> ControlFlow<SelectResult, Picked<'a>> {
        let Walk {
            snapshot,
            pool,
            request,
            affinity,
            ttl_ms,
            window,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let PinStep {
            own_key,
            pinned_account,
            ..
        } = pin_step;
        let rule = moves.rule();
        let figures = figures_of(
            request,
            pin_step,
            moves,
            &narrowed.prior,
            narrowed.replaces_row,
        );
        let ctx = ReadContext::new(state, snapshot, affinity);
        let placed = match directed.to {
            Some(_) => None,
            None => placement_of(
                ctx,
                pool,
                request,
                figures,
                &narrowed.allowed,
                window,
                own_key.as_ref(),
                &narrowed.allowances,
                &eligible.closes,
                &narrowed.verdicts,
                rec,
            ),
        };
        let mut skipped: Vec<Skipped> = Vec::new();
        let (chosen, tier, placement) = if let Some((candidate, reason)) = directed.to {
            // Every station the console draws is recorded, the rungs and the pick naming the bind, the credit or the
            // judged turn as their reason.
            rungs_none(rec, reason);
            rec.step(
                "pick",
                "chosen",
                vec![
                    account_fact(&candidate.account_id),
                    Fact::text("reason", reason),
                ],
            );
            (candidate, None, None)
        } else if let Some((candidate, placement)) = placed {
            (candidate, None, Some(placement))
        } else {
            // The runway breaks the strategy's tie for a move and a failed-over request alone: a fresh session, held at
            // the cap or not, keeps the strategy's own draw among its ties, which spreads new sessions over them.
            let tie_reads: &[(String, FitRead)] = match rule {
                Some((_, _, move_reads)) => move_reads,
                None if request.failed_over.is_some() => &narrowed.reads,
                None => &[],
            };
            let Some((strategy_choice, tier)) = choose(
                state,
                snapshot,
                pool,
                window,
                &narrowed.set,
                tie_reads,
                &narrowed.spent_model,
                request.now,
                request.fallback_ms,
                !narrowed.held,
                own_key.as_ref(),
                rng,
                rec,
            ) else {
                let (pinned, others): (Vec<_>, Vec<_>) = eligible
                    .obstacles
                    .iter()
                    .chain(&narrowed.spent_deadlines)
                    .partition(|(id, _)| Some(id) == pinned_account.as_ref());
                let weighed: Vec<&(String, Obstacle)> = pinned.into_iter().chain(others).collect();
                let names = weighed.iter().map(|(id, o)| weighed_name(id, o)).collect();
                let attempted = weighed.iter().any(|(_, o)| *o == Obstacle::Attempted);
                let mut exhaustion =
                    exhaustion_of(weighed.into_iter().map(|(_, o)| o.clone()).collect());
                // The slot that the request waited for frees on its own, so the end of a sibling's cooldown or of its
                // line's window dates no answer. The relay sets `held_out` for a refused reset wait too, so the
                // condition reads `Attempted` beside it: a pool of cooled accounts alone reads no `Attempted`, and its
                // reset stays the answer.
                if request.held_out
                    && attempted
                    && matches!(
                        exhaustion,
                        Exhaustion::Timed { .. } | Exhaustion::Protected { .. }
                    )
                {
                    exhaustion = Exhaustion::Untimed;
                }
                rec.step(
                    "exhausted",
                    "exhausted",
                    exhausted_facts(&exhaustion, request.at_cap(), names),
                );
                return ControlFlow::Break(SelectResult::Exhausted(exhaustion));
            };
            if narrowed.held {
                // The cohort-aware hold is a cap exemption and nothing more: a session already on an account under
                // any agent lands there rather than waiting, and a still-held subagent waits where its own cohort
                // is rather than on the strategy's unrelated choice. A token count never gets here: it is never held.
                let session_pin = any_agent_pin(
                    state,
                    snapshot,
                    pool,
                    request,
                    &narrowed.allowed,
                    window,
                    ttl_ms,
                    rec,
                );
                if let Some(candidate) = session_pin {
                    rec.step(
                        "hold",
                        "placed",
                        vec![
                            Fact::text("place", "session_pin"),
                            account_fact(&candidate.account_id),
                        ],
                    );
                    (
                        candidate,
                        None,
                        Some(Placement {
                            rung: "with_main",
                            depth: 0,
                            prefix_tokens: 0,
                        }),
                    )
                } else {
                    let ctx = ReadContext::new(state, snapshot, affinity);
                    let cohort =
                        subagent_cohort(ctx, pool, request, &narrowed.allowed, window, rec);
                    let hold = HoldFacts {
                        cohort: cohort.map(|c| c.account_id.clone()),
                        ..hold_facts(
                            request,
                            &cohort.unwrap_or(strategy_choice).account_id,
                            HoldReason::Cap,
                            None,
                            None,
                        )
                    };
                    let place = *rec.hold_place.get_or_insert("strategy_pick");
                    rec.step(
                        "hold",
                        "held",
                        vec![
                            Fact::text("place", place),
                            account_fact(&hold.account_id),
                            Fact::int("bound_ms", seconds_ms(pool.failover.retry_in_place_seconds))
                                .unit("ms"),
                        ],
                    );
                    return ControlFlow::Break(SelectResult::Held(hold));
                }
            } else {
                for c in &narrowed.set {
                    if c.account_id != strategy_choice.account_id {
                        skipped.push(Skipped {
                            account_id: c.account_id.clone(),
                            obstacle: "ranked",
                        });
                    }
                }
                (strategy_choice, Some(tier), None)
            }
        };
        ControlFlow::Continue(Picked {
            chosen,
            tier,
            placement,
            skipped,
        })
    }

    /// The booking of the selection on the account that it lands on, in place of the request's previous one.
    fn book(
        &mut self,
        pin_step: &PinStep,
        moves: &Moves<'a>,
        narrowed: &Narrowed<'a>,
        picked: &Picked<'a>,
    ) {
        let Walk {
            snapshot,
            pool,
            request,
            affinity,
            session,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let chosen = picked.chosen;
        let figures = figures_of(
            request,
            pin_step,
            moves,
            &narrowed.prior,
            narrowed.replaces_row,
        );

        // A move or a fresh placement releases the request's previous booking first, so a failover's booking replaces
        // it on a priced destination and the source's leaves even where the destination books nothing, else the source
        // would carry the rewrite and burn of a stream it no longer serves until the usage, the end or the expiry. A
        // retry in place renews and never reaches here, so its booking stands. A probe never reaches here either, since
        // it stays on its live pin or answers exhausted. Then the selection books its rewrite and burn on the
        // destination until the usage replaces it or the request ends. A count writes no cache, a fast request draws
        // usage credits and no plan window, and the client's classifier call takes no share of a plan window on its
        // judged turn's account and charges at its usage alone elsewhere, so none of them books. A destination without
        // a tier prices nothing, and nothing priced is nothing to book, so an unpriced destination leaves no entry to
        // expire or release.
        state.release_reservation(&request.request_id);
        if !(request.count || request.fast || request.classifier) {
            if let Some(tier) = snapshot.priced_tier(&chosen.account_id) {
                let ctx = ReadContext::new(state, snapshot, affinity);
                let (rewrite, burn, regime) = pin_figures(
                    ctx,
                    pool,
                    &chosen.account_id,
                    request.fit(),
                    figures,
                    tier,
                    request.now,
                );
                if !(rewrite.is_empty() && burn.is_empty()) {
                    let reservation = Reservation {
                        account_id: chosen.account_id.clone(),
                        attempt: request.attempt,
                        pin: session.map(|_| request.pin_key()),
                        model: request.canonical_model.clone(),
                        entrypoint: regime.map(String::from),
                        booked_at: request.now,
                        rewrite,
                        burn,
                        expires_at: request.now + IN_FLIGHT_RECLAIM_MS,
                    };
                    let (step, facts) = reserve_step(&reservation);
                    rec.step(step.step, step.verdict, step.facts);
                    rec.reservation = Some(facts);
                    state.book_reservation(&request.request_id, reservation);
                }
            }
        }
    }

    /// Step 7: a fresh pin with a fresh epoch, for a request that creates one, and the account that the session left.
    fn write_pin(
        &mut self,
        pin_step: &PinStep,
        moves: &Moves<'a>,
        narrowed: &Narrowed<'a>,
        picked: &Picked<'a>,
    ) -> Written {
        let Walk {
            snapshot,
            request,
            affinity,
            session,
            ..
        } = *self;
        let state = &mut *self.state;
        let rec = &mut *self.rec;
        let writes = &mut *self.writes;
        let PinStep {
            lapsed,
            previous_account,
            ..
        } = pin_step;
        let chosen = picked.chosen;
        let own = moves.own();
        let moving = moves.row();
        let migrated = moves.reason();
        let figures = figures_of(
            request,
            pin_step,
            moves,
            &narrowed.prior,
            narrowed.replaces_row,
        );

        let left = previous_account
            .clone()
            .or_else(|| {
                request
                    .failed_over
                    .as_ref()
                    .map(|f| f.from_account_id.clone())
            })
            .filter(|account| account != &chosen.account_id);
        let pin = session.filter(|_| narrowed.creates).map(|session| {
            let live = own.and_then(Own::live).map(|live| &live.row);
            let epoch = state.fresh_epoch();
            // A failover's landing carries the row its source lost and remembers the source as a shed move does, and a
            // deleted account's landing carries the row alone.
            let failed_over = request.failed_over.as_ref();
            let moving = moving.or(failed_over.map(|f| &f.row));
            // A live row released off its account, one idle past the TTL whose last use lies inside `LAPSED_AGENT_MS`,
            // or one left behind by its pool, is the session's too, so the thinking and the compaction mark it carries
            // follow the session onto the new row, the mark under a request that does not read it.
            let replaced = moving.or(live).or(match own {
                Some(Own::Stale(key)) => state.pin(key),
                _ => None,
            });
            if request.agent_id == MAIN_AGENT {
                let ctx = ReadContext::new(state, snapshot, affinity);
                let write = rewrite_write(
                    ctx,
                    request.fit(),
                    figures,
                    Some(&chosen.account_id),
                    request.now,
                );
                let dropped =
                    |model: &str, account: &str, sums: &BTreeMap<String, ThinkingSum>, zeroed| {
                        dropped_thinking(
                            state,
                            snapshot,
                            model,
                            account,
                            sums,
                            zeroed,
                            &chosen.account_id,
                        )
                    };
                let dropped_thinking_tokens = match figures {
                    Figures::Lapsed(kept, _) => dropped(
                        &kept.model,
                        &kept.account_id,
                        &kept.thinking_sums,
                        zeroes_lapsed_sums(kept, request),
                    ),
                    _ => replaced.and_then(|row| {
                        dropped(
                            &row.model,
                            &row.account_id,
                            &row.thinking_sums,
                            zeroes_sums(Some(row), request),
                        )
                    }),
                };
                rec.landing = Some(LandingFigures {
                    rewrite_tokens: write.write_5m + write.write_1h,
                    dropped_thinking_tokens,
                });
            }
            // A placement no rule made still moves the session where it lands a failover on the row its source lost,
            // under the failover's word, or where it replaces a live pin on another account, under the first word of
            // `MOVE_CAUSE_ORDER` the pin's list holds. A pin idle past the TTL expired, and so did one replaced on its
            // own account.
            rec.moved = match failed_over {
                Some(failed) => Some((failed.reason, failed.from_account_id.clone())),
                None => replaced
                    .filter(|row| {
                        migrated.is_none()
                            && row.account_id != chosen.account_id
                            && !rec.released.contains(&"expired")
                    })
                    .map(|row| (move_word(&rec.released), row.account_id.clone())),
            };
            let row = fresh_pin(
                request,
                snapshot,
                session,
                epoch,
                chosen,
                moves
                    .row()
                    .filter(|_| migrated == Some(MigrateReason::Shed))
                    .map(|row| (row.account_id.clone(), SHED_ROUND.to_string()))
                    .or_else(|| {
                        failed_over
                            // The account the stamp would name is gone.
                            .filter(|f| f.reason != "deleted")
                            .map(|f| (f.from_account_id.clone(), f.reason.to_string()))
                    }),
                figures,
                replaced,
            );
            rec.pin_written = Some(PinWritten {
                action: if migrated.is_some() {
                    "moved"
                } else {
                    "created"
                },
                epoch,
                lane: row.lane.clone(),
                refresh_stamped: true,
                hashes_stamped: true,
            });
            let expired = match own {
                Some(Own::Stale(key) | Own::Outlived(key)) => Some(key.clone()),
                Some(Own::None | Own::Live(_)) | None => None,
            };
            replace_expired(state, expired, writes);
            state.put_pin(row.clone());
            // The landing writes the destination's cache, so the pin's next requests wait for this request's head.
            if left.is_some() {
                state.mark_head(
                    &row.key(),
                    &request.request_id,
                    request.attempt,
                    request.now,
                );
            }
            let handed = pin_ref(&row, Some(state.raise_stamp(&row.key())));
            // The record leaves with the pin it fed, a failover's landing among them. Where the placement read none, a
            // record under the key stands beside the new pin until the next purge tick.
            let taken = lapsed
                .as_ref()
                .is_some_and(|(_, stored)| *stored)
                .then(|| state.take_lapsed_agent(&row.key()))
                .flatten();
            writes.push(StateWrite::UpsertPin(row));
            if let Some(record) = taken {
                writes.push(StateWrite::DeleteLapsedAgent(record.key()));
            }
            handed
        });
        Written { pin, left }
    }

    /// The answer of a selection that lands on an account, with its trace.
    fn selected(
        &mut self,
        pin_step: &PinStep,
        eligible: &Eligible<'a>,
        moves: &Moves<'a>,
        narrowed: Narrowed<'a>,
        picked: Picked<'a>,
        written: Written,
    ) -> SelectResult {
        let Walk {
            snapshot,
            pool,
            request,
            ..
        } = *self;
        let state = &*self.state;
        let rec = &*self.rec;
        let chosen = picked.chosen;
        let migrated = moves.reason();

        let mut trace_skipped: Vec<Skipped> = eligible
            .obstacles
            .iter()
            .map(|(account_id, o)| Skipped {
                account_id: account_id.clone(),
                obstacle: o.name(),
            })
            .collect();
        trace_skipped.extend(narrowed.skipped);
        trace_skipped.extend(picked.skipped);
        if picked.tier.is_none() {
            // Rung 3 and `with_main` choose from `allowed` and a directed placement from the eligible set, each ahead
            // of step 6's own partitions, so the account they land on can already carry a partition's label here. The
            // placement itself is proof enough that it serves.
            trace_skipped.retain(|s| s.account_id != chosen.account_id);
        }
        let row_handed = pin_step
            .row_size
            .as_ref()
            .filter(|(account, _)| *account == chosen.account_id)
            .map(|(_, handed)| *handed);
        SelectResult::Selected(Selection {
            account: selected_row(snapshot, &chosen.account_id),
            upstream_model: chosen.upstream_model.clone(),
            pin: written.pin,
            migrated,
            in_overage: state.in_overage(&chosen.account_id, request.now, request.fallback_ms),
            usage_based: snapshot.usage_based(&chosen.account_id),
            shared_windows: shared_windows(state, &chosen.account_id),
            trace: SelectionTrace {
                strategy: pool.strategy.as_str(),
                tier: picked.tier,
                renewed: false,
                // The spent rule's move off an account at a line reads the line's word.
                moved: migrated
                    .map(|reason| match (reason, rec.spent_line) {
                        (MigrateReason::Spent, Some(line)) => line.as_str(),
                        _ => reason.as_str(),
                    })
                    .or(rec.moved.as_ref().map(|(word, _)| *word)),
                skipped: trace_skipped,
                placement: picked.placement,
                cohort_hold: cohort_hold(&request.holds),
            },
            pool_id: pool.id.clone(),
            left: written.left,
            judged: None,
            previous_row: row_handed,
        })
    }
}

/// The request's own figures, which the fit, the placement's rungs, the booking and the landing price alike. A
/// failover's landing keeps the row its source lost, whatever record the agent left.
fn figures_of<'f>(
    request: &'f SelectRequest,
    pin_step: &'f PinStep,
    moves: &'f Moves<'_>,
    prior: &'f [PinRow],
    replaces_row: bool,
) -> Figures<'f> {
    let own = moves.own();
    let moving = moves.row();
    match (moving, &request.failed_over, &pin_step.lapsed) {
        (Some(row), ..) => Figures::Pin(row),
        (None, Some(failed_over), _) => Figures::FailedOver(failed_over),
        (None, None, Some((kept, _))) => Figures::Lapsed(kept, prior),
        (None, None, None) if replaces_row => match own.and_then(Own::live) {
            Some(live) => Figures::Replaced(&live.row),
            None => Figures::LeftBehind(prior),
        },
        (None, None, None) => Figures::Fresh(prior),
    }
}

/// The size a selection that lands on the account of the pin row step 1 read hands on: the row's
/// `last_input_tokens`, none for a row that has seen no usage report and for a turn `warmth_of` reads as compacted, on
/// another lane or restarted, whose cache the expiry count must not read against the size.
fn handed_size(last_input_tokens: u64, cause: WarmthCause) -> Option<u64> {
    match cause {
        WarmthCause::Compacted | WarmthCause::LaneChanged | WarmthCause::StaticRestart => None,
        _ => (last_input_tokens > 0).then_some(last_input_tokens),
    }
}

/// What a selection that lands on the account of the pin row step 1 read hands on to the expiry count: the size as
/// `handed_size` answers it, whether the row's entry was past its lifetime at the request's instant, and whether the
/// row carried `ended` and the keepalive's stop, which the request's `pin_ended` and `keepalive_stopped` tell. `None`
/// wherever the size is, and for the turn whose body confirms the row's compaction, whose prompt the size says nothing
/// about.
fn handed_row(row: &PinRow, request: &SelectRequest, cause: WarmthCause) -> Option<PreviousRow> {
    // `warmth_of` reads a token count ahead of the header, so a count under the header confirms no compaction and
    // hands on the row's size.
    if !request.count && zeroes_sums(Some(row), request) {
        return None;
    }
    handed_size(row.last_input_tokens, cause).map(|input_tokens| PreviousRow {
        agent_released: request.pin_ended,
        keepalive_stopped: request.keepalive_stopped,
        entry_expired: !warm(row, request.now),
        input_tokens,
    })
}

/// Records each move rule as not run for `reason`.
fn rules_not_run(rec: &mut Recorder, reason: &'static str) {
    for rule in MigrateReason::ORDER {
        rec.step(rule.step(), "not_run", vec![Fact::text("reason", reason)]);
    }
}

/// Takes the row of a move off the state. The session's pace stays, since the landing writes its row under the same
/// key.
fn take_off(
    state: &mut RoutingState,
    key: PinKey,
    row: &PinRow,
    writes: &mut Vec<StateWrite>,
    rec: &mut Recorder,
) {
    state.remove_pin(&key);
    writes.push(StateWrite::DeletePin(key));
    // The mark leaves with the row the move takes off the account it was made on.
    if let Some(mark) = standing_mark(row) {
        rec.mark_cleared = Some(mark_cleared_of(mark, "moved", None));
    }
}

/// Takes the row step 1 found idle past the TTL or left behind by its pool off the state, ahead of the pin that
/// replaces it under its key, as a move takes its source's row. The session's pace ends with that row, so the landing
/// starts with none rather than reading the idle time as one long gap.
fn replace_expired(
    state: &mut RoutingState,
    expired: Option<PinKey>,
    writes: &mut Vec<StateWrite>,
) {
    let Some(key) = expired else {
        return;
    };
    if let Some(old) = state.remove_pin(&key) {
        state.drop_pace(&old.key());
    }
    writes.push(StateWrite::DeletePin(key));
}

/// A pin under `session` on `chosen`, created by this request with the request's hashes stamped. `shed` is the source
/// and the word a shed move or a failover's landing stamps, `None` on a deleted account's landing. `figures` are the
/// request's own, as `figures_of` reads them. The row of a move, or the one a failover or the purge of a deleted
/// account took off its account, hands on its burn averages, the classifier copy's model and the last prompt, so the
/// destination's projection counts the pin from the moment it lands, the copy keeps its price and a later move prices
/// its rewrite from a figure. A live pin that the placement replaces hands on its burn copies, and a row that its pool
/// left behind none. A returning agent's record, or the one a row idle past the TTL stands in for, hands on its burn
/// copies, decayed from the placement on, and where the placement replaces no row its sums and its mark. `replaced` is
/// any row of the pin the placement replaces and hands over, a moved or failed-over one among them, whose thinking sums
/// of the holders `snapshot` carries and whose compaction mark the new row takes on. A row idle past `LAPSED_AGENT_MS`
/// is replaced and not handed over. The request that reads the mark writes the new row without it. Each other request
/// carries a marked source's mark with the source's last prompt, which the turn behind it compares its body with.
#[allow(clippy::too_many_arguments)]
fn fresh_pin(
    request: &SelectRequest,
    snapshot: &RegistrySnapshot,
    session: &str,
    epoch: u64,
    chosen: &Candidate,
    shed: Option<(String, String)>,
    figures: Figures<'_>,
    replaced: Option<&PinRow>,
) -> PinRow {
    // The rates are typed tokens per second and carry no unit, so the copy needs no re-pricing.
    let (burn, burn_at, burn_banded, burn_fast, burn_unmetered, burn_unmetered_model) =
        match figures {
            // A live pin that the placement replaces with no move hands on its burn as a moving row does, so the
            // session's measured figure does not end at an account that could not serve.
            Figures::Pin(row)
            | Figures::FailedOver(FailedOver { row, .. })
            | Figures::Replaced(row) => (
                row.burn,
                row.burn_at,
                row.burn_banded,
                row.burn_fast,
                row.burn_unmetered,
                row.burn_unmetered_model.clone(),
            ),
            // A record that kept no burn gives a pin that no usage renewed, which names no fold.
            Figures::Lapsed(kept, _) => (
                kept.burn,
                kept_burn(kept).then_some(request.now),
                kept.burn_banded,
                kept.burn_fast,
                kept.burn_unmetered,
                kept.burn_unmetered_model.clone(),
            ),
            Figures::Fresh(_) | Figures::LeftBehind(_) => Default::default(),
        };
    // The mark comes off the source the sums come off, and the request that reads it writes none. A source with no
    // moved or failed-over row hands on its last prompt beside the mark alone, since the turn behind the request
    // compares its body with that prompt.
    let (thinking_sums, compacted, marked_last, bind_before) = match (replaced, figures) {
        (Some(row), _) => (
            handed_sums(
                &row.thinking_sums,
                zeroes_sums(Some(row), request),
                snapshot,
            ),
            row.compacted && !reads_mark(request),
            row.last_input_tokens,
            row.bind.as_ref(),
        ),
        (None, Figures::Lapsed(kept, _)) => (
            handed_sums(
                &kept.thinking_sums,
                zeroes_lapsed_sums(kept, request),
                snapshot,
            ),
            kept.compacted && !reads_mark(request),
            kept.last_input_tokens,
            kept.bind.as_ref(),
        ),
        (None, _) => (BTreeMap::new(), false, 0, None),
    };
    let last_input_tokens = match figures {
        Figures::Pin(row) | Figures::FailedOver(FailedOver { row, .. }) => row.last_input_tokens,
        _ if compacted => marked_last,
        _ => 0,
    };
    let mut row = PinRow {
        key_id: request.key_id.clone(),
        session_id: session.to_string(),
        agent_id: request.agent_id.clone(),
        model: request.canonical_model.clone(),
        account_id: chosen.account_id.clone(),
        epoch,
        created_at: request.now,
        last_used_at: request.now,
        // The generation the relay admitted this request under, not the snapshot's: a key deleted and created
        // again under its id between admission and here must not stamp the new holder's generation on a pin
        // this request's old one is choosing.
        key_generation: request.key_generation,
        incarnation: chosen.incarnation,
        burn,
        burn_at,
        burn_banded,
        burn_fast,
        burn_unmetered,
        burn_unmetered_model,
        last_input_tokens,
        // A fresh pin has no cache to be cold about, and its TTL is the default until the first report.
        last_refresh_at: request.now,
        cache_ttl_ms: FIVE_MINUTES_MS,
        // A shed move and a failover's landing remember the source for the dwell, so no round sends the session
        // straight back, and the word the status page and the record name the stamp by. Every other move clears it, a
        // deleted account's landing among them.
        shed: shed.map(|(from, reason)| ShedStamp {
            from,
            at: request.now,
            reason: Some(reason),
        }),
        static_hash: None,
        tail_hash: None,
        lane: request.lane.clone(),
        entrypoint: request.entrypoint.clone(),
        mark: None,
        auxiliary_only: placed_auxiliary_only(request),
        effort: request.effort.clone(),
        ended: false,
        thinking_sums,
        // A request that carries no conversation replaces a bound row or takes a bound record only once the account
        // that holds the state is gone, so its pin starts free. A request that carries the conversation states the
        // class of its own body, and the start of a bind of that class carries over.
        bind: if carries_conversation(request) {
            stated_bind(request, bind_before)
        } else {
            None
        },
        compacted,
        parent_agent_id: None,
        marker: true,
        keepalive_stopped: false,
    };
    stamp_hashes(&mut row, request);
    row
}

/// The pin a selection hands out as the row it placed or renewed holds it, with the stamp count the selection raised.
fn pin_ref(row: &PinRow, stamp: Option<u64>) -> PinRef {
    PinRef {
        key_id: row.key_id.clone(),
        session_id: row.session_id.clone(),
        agent_id: row.agent_id.clone(),
        model: row.model.clone(),
        epoch: row.epoch,
        lane: row.lane.clone(),
        entrypoint: row.entrypoint.clone(),
        effort: row.effort.clone(),
        stamp,
    }
}

/// Every path that selects an account has already passed it through `obstacle`, which answers `Deleted` for
/// an id the snapshot does not hold, so the row is there.
fn selected_row(snapshot: &RegistrySnapshot, account_id: &str) -> AccountRow {
    snapshot
        .account(account_id)
        .cloned()
        .expect("a selected account is one the snapshot the selection ran against holds")
}
