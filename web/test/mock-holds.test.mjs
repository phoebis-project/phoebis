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
// crates/relay/src/exhaustion.rs, `exhaustion_status` in crates/routing/src/select.rs): untimed at the first minute and
// timed at the second. The relay sets a request's hold deadline at its first hold (`hold_deadline` in
// crates/relay/src/messages.rs), 60 s on in both pools. The first turn's hold of 868 ms started at its arrival,
// 18:44:49.297, and its attempt ended at 18:44:50.872, so its last wait runs 58,425 ms to the deadline. The second turn
// held nothing ahead of its attempts, so its last wait runs the whole bound from its last attempt's end, 15:24:40.604.
// Each column after the answer: the row's id, its duration, its hold, and its exhausted record's instant with the ms of
// its last hold.
const CLOCKS = [
  [
    '2026-09-28T21:35:00Z',
    'a traced hold',
    ['accounts_unavailable', 503, 'exhausted'],
    'req_68411970-1fc',
    60_000,
    { cohort: null, heldMs: 59_293, waitedOn: ['secondary', 'primary'], waits: [{ heldMs: 868, reason: 'cap' }, { heldMs: 58_425, reason: 'cap' }] },
    ['2026-09-28T18:45:49.297Z', 58_425],
  ],
  [
    '2026-09-29T04:39:00Z',
    'a failover',
    ['accounts_exhausted', 429, 'exhausted'],
    'req_65342290-710',
    61_521,
    { cohort: null, heldMs: 60_000, waitedOn: ['primary'], waits: [{ heldMs: 60_000, reason: 'cap' }] },
    ['2026-09-28T15:25:40.604Z', 60_000],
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
    // The request's last decision answers it where its last hold ran out, and the routing log's row reads that wait.
    const around = { from: new Date(Date.parse(row.at) - 15 * 60_000).toISOString(), to: new Date(Date.parse(row.at) + 15 * 60_000).toISOString() };
    const last = (await api.listRoutingLog({ ...around, request: row.id })).rows.filter((r) => r.type === 'decision').sort((x, y) => x.seq - y.seq).at(-1);
    const record = await api.getDecision(row.id, last.seq);
    assert.deepEqual([record.outcome.kind, record.request.at, record.request.holds.at(-1).heldMs], ['exhausted', ...exhausted], "the exhausted record's instant and its last hold");
    assert.equal(last.fact.find((f) => f.key === 'held')?.value, exhausted[1], "the routing log's row reads the last wait");
  });
}

// In UTC this minute's at-cap row, refused before any attempt, is a desktop Opus turn, which asked for fast.
test('a request refused at the cap before any attempt lists under the fast speed it asked for and not under standard', async () => {
  const api = new (await storyAt('2026-09-30T10:02:00Z')).MockApi();
  const { requests } = await api.listRequests({ held: true, limit: 1_000 });
  const row = requests.find((r) => r.held !== null && r.attempts.length === 0);
  assert.equal(row?.shape.requestedSpeed, 'fast', 'the story holds an at-cap row that asked for fast');
  const listed = async (speed) => (await api.listRequests({ limit: 1_000, speeds: [speed] })).requests.some((r) => r.id === row.id);
  assert.deepEqual([await listed('fast'), await listed('standard')], [true, false]);
});

// In UTC this minute draws a renewal of a compacted turn. `warmth_of` (crates/routing/src/select.rs) reads the
// compaction ahead of the class, so the pin reads cold and the renewal stamps the refresh and the hashes.
test('a drawn renewal of a compacted turn reads its pin cold and stamps it', async () => {
  const api = new (await storyAt('2026-10-05T18:29:00Z')).MockApi();
  const record = await api.getDecision('req_4bcd611e-da7', 1);
  assert.deepEqual([record?.outcome.kind, record?.request.flags.contextCompacted], ['renewed', true], 'the minute draws the compacted renewal');
  const renew = record.walk.find((w) => w.step === 'renew')?.facts ?? [];
  const stamped = (key) => renew.find((f) => f.key === key)?.value;
  const read = [record.pin.warmth, record.pin.warmthCause, stamped('refresh_stamped'), stamped('hashes_stamped'), record.outcome.pinWritten?.refreshStamped, record.outcome.pinWritten?.hashesStamped];
  assert.deepEqual(read, ['cold', 'compacted', true, true, true, true]);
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
