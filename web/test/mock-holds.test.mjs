import assert from 'node:assert/strict';
import { test } from 'node:test';

// The mock skips its draws by the local hour and every minute below is chosen in UTC, so the file runs there whatever
// the host's zone; `node --test` gives each file a process of its own.
process.env.TZ = 'UTC';

// The mock draws its story from the clock it loads at, so each minute loads a copy of the bundle of its own.
const storyAt = async (at) => {
  const wall = Date.now;
  Date.now = () => Date.parse(at);
  try {
    return await import(`./dist/api.js?at=${at}`);
  } finally {
    Date.now = wall;
  }
};

// In UTC, the first minute draws a turn whose attempt's trace already held; the second draws no failed turn with one
// attempt, so a turn that failed over takes the story. Behind its dialed legs the relay answers the turn by the kind of
// exhaustion that its pool's members name where the hold ran out (`exhaustion_code` and `exhaustion_class` in
// crates/relay/src/exhaustion.rs, `exhaustion_status` in crates/routing/src/select.rs): untimed at both minutes, since
// the slot frees on its own, although primary is cooled behind its 429 at the second. The relay sets a request's hold
// deadline at its first hold (`hold_deadline` in crates/relay/src/messages/attempts.rs), 60 s on in both pools. The
// first turn's hold of 990 ms started at its arrival, 07:27:40.502, and its attempt ended at 07:27:42.037, so its last
// wait runs 58,465 ms to the deadline. The second turn held nothing ahead of its attempts, so its last wait runs the
// whole bound from its last attempt's end, 23:36:58.061. Each column after the answer: the row's id, its duration, its
// hold, and its exhausted record's instant with the ms of its last hold.
const CLOCKS = [
  [
    '2026-09-18T06:30:00Z',
    'a traced hold',
    ['accounts_unavailable', 503, 'exhausted'],
    'req_74395bc6-0f5',
    60_000,
    { cohort: null, heldMs: 59_455, waitedOn: ['secondary', 'primary'], waits: [{ heldMs: 990, reason: 'cap' }, { heldMs: 58_465, reason: 'cap' }] },
    ['2026-09-17T07:28:40.502Z', 58_465],
  ],
  [
    '2026-09-16T19:30:00Z',
    'a failover',
    ['accounts_unavailable', 503, 'exhausted'],
    'req_3912c294-7a2',
    61_299,
    { cohort: null, heldMs: 60_000, waitedOn: ['overflow'], waits: [{ heldMs: 60_000, reason: 'cap' }] },
    ['2026-09-15T23:37:58.061Z', 60_000],
  ],
];

for (const [at, branch, answer, id, durationMs, held, exhausted] of CLOCKS) {
  test(`a request held after its attempts carries every hold they named plus the rest of its bound, at ${at}`, async () => {
    const api = new (await storyAt(at)).MockApi();
    const { requests } = await api.listRequests({ held: true, limit: 1_000 });
    // The row's code names only the kind of exhaustion that the relay answered, so the find reads the dialed run-out
    // from its hold: its last wait names an account that no attempt tried, past the hold its attempts' traces name. A
    // hold ahead of the first attempt can wait on such an account too.
    const tracedOf = (r) => [...r.attempts].reverse().find((a) => a.selection?.cohortHold)?.selection.cohortHold ?? null;
    const row = requests.find((r) => r.attempts.length > 0 && r.held.waitedOn.length > 0 && !r.attempts.some((a) => a.accountId === r.held.waitedOn.at(-1)) && r.held.waits.length > (tracedOf(r)?.waits.length ?? 0));
    assert.equal(row?.id, id, 'the story holds a request that waited out its bound after an attempt');
    const traced = tracedOf(row);
    assert.ok(branch === 'a traced hold' ? traced !== null : row.attempts.length > 1, `the minute draws ${branch}`);
    assert.deepEqual([row.durationMs, row.held], [durationMs, held], 'the last wait runs out at the deadline of the first hold');
    assert.ok(row.attempts.every((a) => a.selection?.cohortHold?.heldMs !== row.held.heldMs), "no attempt's trace names the whole wait");
    assert.deepEqual([row.errorCode, row.status, row.outcome], answer, "the relay's answer behind a dialed leg");
    assert.equal(row.accountId, row.attempts.at(-1).accountId, 'the row names the account of its last attempt');
    // The request's last decision answers it where its last hold ran out, and the routing log's row reads that wait. The
    // router's `finish` (crates/routing/src/select.rs) opens the outcome with `cohort_hold` of every hold so far, so the
    // record sums the waits as the row does.
    const around = { from: new Date(Date.parse(row.at) - 15 * 60_000).toISOString(), to: new Date(Date.parse(row.at) + 15 * 60_000).toISOString() };
    const last = (await api.listRoutingLog({ ...around, request: row.id })).rows.filter((r) => r.type === 'decision').sort((x, y) => x.seq - y.seq).at(-1);
    const record = await api.getDecision(row.id, last.seq);
    assert.deepEqual([record.outcome.kind, record.request.at, record.request.holds.at(-1).heldMs], ['exhausted', ...exhausted], "the exhausted record's instant and its last hold");
    assert.deepEqual(record.outcome.cohortHold, held, "the exhausted record carries every hold that the row names");
    assert.equal(last.fact.find((f) => f.key === 'held')?.value, exhausted[1], "the routing log's row reads the last wait");
  });
}

// In UTC this minute's at-cap row, refused before any attempt, is a desktop Opus turn, which asked for fast.
test('a request refused at the cap before any attempt lists under the fast speed it asked for and not under standard', async () => {
  const api = new (await storyAt('2026-09-16T11:30:00Z')).MockApi();
  const { requests } = await api.listRequests({ held: true, limit: 1_000 });
  const row = requests.find((r) => r.held !== null && r.attempts.length === 0);
  assert.equal(row?.shape.requestedSpeed, 'fast', 'the story holds an at-cap row that asked for fast');
  const listed = async (speed) => (await api.listRequests({ limit: 1_000, speeds: [speed] })).requests.some((r) => r.id === row.id);
  assert.deepEqual([await listed('fast'), await listed('standard')], [true, false]);
});

// In UTC this minute draws a renewal of a compacted turn. `warmth_of` (crates/routing/src/select.rs) reads the
// compaction ahead of the class, so the pin reads cold and the renewal stamps the refresh and the hashes.
test('a drawn renewal of a compacted turn reads its pin cold and stamps it', async () => {
  const api = new (await storyAt('2026-09-17T00:30:00Z')).MockApi();
  const record = await api.getDecision('req_cf036703-118', 1);
  assert.deepEqual([record?.outcome.kind, record?.request.flags.contextCompacted], ['renewed', true], 'the minute draws the compacted renewal');
  const renew = record.walk.find((w) => w.step === 'renew')?.facts ?? [];
  const stamped = (key) => renew.find((f) => f.key === key)?.value;
  const read = [record.pin.warmth, record.pin.warmthCause, stamped('refresh_stamped'), stamped('hashes_stamped'), record.outcome.pinWritten?.refreshStamped, record.outcome.pinWritten?.hashesStamped];
  assert.deepEqual(read, ['cold', 'compacted', true, true, true, true]);
});

// In UTC this minute draws two renewals of one main pin on secondary: an auxiliary call at 09:03:40.052, which leaves
// the pin untouched, and a main turn behind it at another effort than the call's. The router's `renew`
// (crates/routing/src/select/walk.rs) moves the refresh and the lane only where it stamps the refresh, so the turn
// reads both as the request before the call wrote them.
test('a renewal behind an untouched one reads the refresh and the lane of the request before both', async () => {
  const api = new (await storyAt('2026-09-23T03:30:00Z')).MockApi();
  const [call, turn] = await Promise.all([api.getDecision('req_72254170-7f5', 1), api.getDecision('req_7262496b-23c', 1)]);
  assert.deepEqual([call?.pin.warmth, call?.pin.warmthCause, call?.request.lane.effort, turn?.request.lane.effort], ['untouched', 'class_auxiliary', '-', 'high'], 'the minute draws the untouched call');
  assert.deepEqual([turn.pin.accountId, turn.pin.epoch], [call.pin.accountId, call.pin.epoch], 'both renew one pin');
  const renewLane = call.walk.find((w) => w.step === 'renew')?.facts.find((f) => f.key === 'lane')?.value;
  assert.deepEqual([renewLane, call.outcome.pinWritten?.lane], ['claude-sonnet-4-5|standard|enabled|high', 'claude-sonnet-4-5|standard|enabled|high'], "the call's renewal names the row's lane");
  assert.deepEqual([turn.pin.lastRefreshAt, turn.pin.lane, turn.pin.warmth, turn.pin.warmthCause], ['2026-09-22T08:54:40.598Z', 'claude-sonnet-4-5|standard|enabled|high', 'refresh', 'class_refreshes']);
});

// The story's probe `req_0b7c2d94-e61` renews the pin of the subagent `e90b` on secondary at 10:59:30, and its answer
// lands 900 ms on with a cache read. The router's renewal report of such a probe stamps the refresh and the pin's last
// use then (crates/routing/src/task.rs), so the subagent's turn behind it reads that instant for both.
test("a turn behind a probe that read the cache reads the refresh at the probe's answer", async () => {
  const api = new (await storyAt('2026-09-16T14:30:00Z')).MockApi();
  const [probe, turn] = await Promise.all([api.getDecision('req_0b7c2d94-e61', 1), api.getDecision('req_1eaa9bc1-a18', 1)]);
  assert.deepEqual([probe?.pin.warmthCause, probe?.pin.epoch], ['probe', turn?.pin.epoch], "the probe renews the turn's pin");
  assert.equal(turn.pin.lastRefreshAt, '2026-09-16T10:59:30.900Z');
  assert.deepEqual([turn.pin.lastUsedAt, turn.pin.idleMs, turn.pin.refreshAgeMs], ['2026-09-16T10:59:30.900Z', 29_100, 29_100], "the pin's last use and its idle age read the probe's answer");
});

// Catches a mock that refreshes a pin at each answered probe, by both rows, and one that reads the answer's status in
// place of its usage, by the second. The router reports a probe's renewal only where the answer's usage names a cache
// read or a cache write (`Renewal::send` in crates/relay/src/stream.rs). The probe `req_4ea9f4b6-4a2` was answered 502
// after 157 ms, and `req_f4d009ea-05d` was answered 200 after 17,046 ms with no cache figure. Each leaves the refresh
// at the selection of the placement ahead of it, and its own selection is the pin's last use.
for (const [at, probeId, turnId, refreshedAt, usedAt] of [
  ['2026-09-16T22:30:00Z', 'req_4ea9f4b6-4a2', 'req_4cd14acd-7fb', '2026-09-16T18:00:05.488Z', '2026-09-16T18:04:23.288Z'],
  ['2026-09-20T05:30:00Z', 'req_f4d009ea-05d', 'req_a577b42c-ab9', '2026-09-20T00:46:56.351Z', '2026-09-20T00:51:04.219Z'],
]) {
  test(`a turn behind a probe that touched no cache reads the refresh of the request ahead of the probe, at ${at}`, async () => {
    const api = new (await storyAt(at)).MockApi();
    const [probe, turn] = await Promise.all([api.getDecision(probeId, 1), api.getDecision(turnId, 1)]);
    assert.deepEqual([probe?.pin.warmthCause, probe?.pin.epoch], ['probe', turn?.pin.epoch], "the probe was sent on the turn's pin");
    assert.deepEqual([turn.pin.lastRefreshAt, turn.pin.lastUsedAt], [refreshedAt, usedAt]);
  });
}

// Catches a walk of the session's turns that stamps the refresh at a probe whose answer touched no cache. The turn
// `req_4cd14acd-7fb` selects at 18:07:36.517, 451,029 ms behind the selection of the placement that last refreshed its
// pin and 193,229 ms behind the probe's. The pin's entries live for 300,000 ms, so the router counts the turn's entry
// past its lifetime (`handed_row` in crates/routing/src/select/walk.rs).
test('a turn past the lifetime of the entry that a probe did not refresh reads the entry expired', async () => {
  const api = new (await storyAt('2026-09-16T22:30:00Z')).MockApi();
  const turn = (await api.getRequest('req_4cd14acd-7fb'))?.request;
  assert.deepEqual(turn?.attempts.map((a) => a.entryExpired), [true]);
});

// Catches a record that judges its pin's window from the selection's stamp alone. The turn `req_5cc1245b-60f` selects
// at 11:59:28.266, 611,241 ms behind the selection of `req_d8f29afb-61c`, the request that last wrote its pin, and
// 591,306 ms behind that request's renewal report at the end of its one attempt, 11:49:36.960. The router stamps the
// pin's last use again at that report (crates/routing/src/task.rs), so the pin stands live inside the pool's window of
// 600,000 ms. A read of the selection's stamp falls through to the trace's own row and its idle age of 0.
test("a turn past its pin's window from the last selection and inside it from that request's renewal report reads the row the report left", async () => {
  const api = new (await storyAt('2026-09-16T11:30:00Z')).MockApi();
  const turn = await api.getDecision('req_5cc1245b-60f', 1);
  assert.deepEqual([turn?.pin.lastUsedAt, turn?.pin.idleMs], ['2026-09-15T11:49:36.960Z', 591_306]);
});

// Catches a row that keeps the renewal report of the request that wrote it last in place of a report that ends later.
// The story's two rows that the router's own stop cut overlap on one pin: the placement `req_7a2c4e91-d03` selects
// primary at 03:11:55.000 and its one attempt ends 2,900 ms on, at 03:11:57.900, while the renewal `req_c58d1f3a-e67`
// selects at 03:11:57.000 and ends at 03:11:57.400. The router stamps the pin's last use at each report of its epoch
// (crates/routing/src/task.rs), so the turn `req_fac8d239-9bf`, which this load draws at 03:21:24.161, reads the
// placement's end and an idle age of 566,261 ms.
test('a turn behind two overlapping requests of its pin reads the later of their renewal reports', async () => {
  const api = new (await storyAt('2026-09-22T11:30:00Z')).MockApi();
  const turn = await api.getDecision('req_fac8d239-9bf', 1);
  assert.deepEqual([turn?.pin.lastUsedAt, turn?.pin.idleMs], ['2026-09-22T03:11:57.900Z', 566_261]);
});

// Catches a walk of the session's turns that hands a token count the row under its key. In UTC this minute draws the
// main turn `req_221581f6-1f6`, which leaves its pin on primary at 07:42:46.667 with a size of 91,243 tokens, and
// 431,971 ms later, inside the pool's window of 600,000 ms, the count `req_75cbdf7a-d18` under the same key. The count
// carries no marker and `all` pins when cached, so the router's `run` (crates/routing/src/select/walk.rs) gives it no
// session to pin under and hands it no row, though it lands on the pin's account.
test('a token count that reads no pin is handed no size of the row under its key', async () => {
  const api = new (await storyAt('2026-09-17T20:30:00Z')).MockApi();
  const [turn, count] = (await Promise.all(['req_221581f6-1f6', 'req_75cbdf7a-d18'].map((id) => api.getRequest(id)))).map((detail) => detail?.request);
  const keyOf = (r) => [r?.keyId, r?.sessionId, r?.agentId, r?.canonicalModel];
  assert.deepEqual([count?.kind, keyOf(count), turn?.accountId], ['count_tokens', keyOf(turn), 'primary'], "the minute draws the count under the turn's key");
  assert.deepEqual(count.attempts.map((a) => [a.accountId, a.previousInputTokens]), [['primary', null]]);
});

// The routing log's story holds one subagent request on its cohort's account and places it there once a slot frees,
// at whichever clock the mock loads.
for (const [at] of CLOCKS) {
  test(`the mock's held records agree with the trail, at ${at}`, async () => {
    const api = new (await storyAt(at)).MockApi();
    const { requests } = await api.listRequests({ held: true, limit: 1_000 });
    const row = requests.find((r) => r.id === 'req_69e30548-32e');
    assert.ok(row, "the story's held request lists among the held");
    const [hold, placement] = await Promise.all([api.getDecision(row.id, 1), api.getDecision(row.id, 2)]);
    assert.deepEqual([hold.outcome.kind, placement.outcome.kind], ['held', 'placed']);
    assert.deepEqual([hold.request.attempt, placement.request.attempt], [1, 1], 'the hold and the placement after it are two decisions of one attempt');
    const bound = (await api.listPools()).find((p) => p.id === row.poolId).retryInPlaceSeconds * 1_000;
    assert.equal(hold.outcome.hold.boundMs, bound, "the hold's bound is the pool's");
    assert.equal(hold.outcome.hold.accountId, row.held.waitedOn.at(-1), 'the hold waits where the trail says it waited');
    assert.equal(placement.outcome.accountId, row.attempts[0].accountId, 'the placement dispatched the attempt the trail lists');
    assert.deepEqual(placement.outcome.cohortHold, row.held, "the placement carries the request's hold");
    assert.deepEqual(row.attempts[0].selection.cohortHold, row.held, "the attempt's trace names the hold the record placed after");
    const around = { from: new Date(Date.parse(row.at) - 15 * 60_000).toISOString(), to: new Date(Date.parse(row.at) + 15 * 60_000).toISOString() };
    const page = await api.listRoutingLog({ ...around, request: row.id });
    const decisions = page.rows.filter((r) => r.type === 'decision').sort((x, y) => x.seq - y.seq);
    assert.deepEqual(decisions.map((d) => [d.seq, d.kind]), [[1, 'held'], [2, 'placed']]);
    assert.deepEqual(decisions[1].fact, [{ entity: null, key: 'held', unit: 'ms', value: row.held.heldMs }], 'the placement after the hold reads the wait the trail names');
    assert.equal(page.counts.decisions, 2);
  });
}
