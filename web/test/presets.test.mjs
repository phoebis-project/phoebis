import assert from 'node:assert/strict';
import { test } from 'node:test';
import * as d from './dist/api.js';

test('a preset is derived from the values and custom when none matches', () => {
  for (const name of ['balanced', 'conservative', 'fast']) {
    assert.equal(d.sheddingPresetOf(d.SHEDDING_PRESETS[name]), name);
    assert.equal(d.failoverPresetOf(d.FAILOVER_PRESETS[name]), name);
  }
  const shedding = d.SHEDDING_PRESETS.balanced;
  for (const off of [{ shedCap: 0.4 }, { burnAverageSeconds: 1_801 }, { shedDwellSeconds: 899 }]) assert.equal(d.sheddingPresetOf({ ...shedding, ...off }), 'custom', JSON.stringify(off));
  assert.equal(d.sheddingPresetOf({ ...d.SHEDDING_PRESETS.conservative, shedCap: 0.1 + 0.2 }), 'conservative', 'a cap that reads back a rounding off still names its preset');
  assert.deepEqual(
    [
      d.failoverPresetOf({ inFlightCap: 16, retryInPlaceSeconds: 60 }),
      d.failoverPresetOf({ inFlightCap: 16, retryInPlaceSeconds: 120 }),
      d.failoverPresetOf({ inFlightCap: 16, retryInPlaceSeconds: 20 }),
    ],
    ['balanced', 'conservative', 'custom'],
    'balanced and conservative share the cap, so the retry-in-place bound alone tells them apart',
  );
  for (const off of [{ inFlightCap: 9 }, { retryInPlaceSeconds: 21 }]) assert.equal(d.failoverPresetOf({ ...d.FAILOVER_PRESETS.fast, ...off }), 'custom', JSON.stringify(off));
});

test('a preset sets the cap, the average and the dwell and never the switch, so applying one leaves the switch as it was', () => {
  for (const [name, values] of Object.entries(d.SHEDDING_PRESETS)) assert.deepEqual(Object.keys(values).sort(), ['burnAverageSeconds', 'shedCap', 'shedDwellSeconds'], name);
  for (const [name, values] of Object.entries(d.FAILOVER_PRESETS)) assert.deepEqual(Object.keys(values).sort(), ['inFlightCap', 'retryInPlaceSeconds'], name);
  for (const on of [true, false]) {
    for (const name of ['balanced', 'conservative', 'fast']) {
      const applied = { ...{ ...d.SHEDDING_PRESETS.fast, fiveHourCeiling: 0.9, fiveHourShedding: on, weeklyCeiling: 0.9 }, ...d.SHEDDING_PRESETS[name] };
      assert.deepEqual([applied.fiveHourShedding, applied.fiveHourCeiling, applied.weeklyCeiling, d.sheddingPresetOf(applied)], [on, 0.9, 0.9, name], `${name} with the switch ${on ? 'on' : 'off'}`);
    }
  }
  const untouched = ['returnToPlan', 'returnToPlanDwellSeconds', 'slowDown', 'slowDownHoldSeconds', 'slowDownStretchSeconds'];
  for (const [name, values] of [...Object.entries(d.SHEDDING_PRESETS), ...Object.entries(d.FAILOVER_PRESETS)]) {
    assert.deepEqual(Object.keys(values).filter((key) => untouched.includes(key)), [], `${name} reaches none of the slow-down and return-to-plan fields`);
  }
});

const NOW = Date.parse('2026-09-16T14:30:00Z');
const MINUTE = 60_000;
const HOUR = 60 * MINUTE;
const at = (ms) => new Date(ms).toISOString();

/** A weekly reset three days out. */
const WEEKS_RESET = at(NOW + 72 * HOUR);

/**
 * A window as the account routes serve it: its projection runs to the horizon `horizonIn` from now, and `burn` is the
 * share of it the account's sessions burn an hour. A null projection is a window the router holds no reading of.
 */
const win = (id, projection, horizonIn = 2 * HOUR, burn = 0.01) => ({
  burn: projection === null ? null : burn,
  horizon: projection === null ? null : at(NOW + horizonIn),
  id,
  label: id,
  observedAt: at(NOW),
  periodHours: id === '5h' ? 5 : 168,
  projection,
  resetsAt: id === '5h' ? null : WEEKS_RESET,
  utilization: 0.5,
});
/** A subscription account with its 5-hour and 7-day projections. */
const oauth = (id, five, seven) => ({ fableWindow: null, id, kind: 'oauth', label: id, planEndedAt: null, windows: [win('5h', five), win('7d', seven, 5 * HOUR)] });

/**
 * An account as the routes serve it with its slow-down read at `factor` and a stretch of `stretchMinutes` against 30,
 * the holds having realized `speed`.
 */
const slowedAccount = (id, factor, stretchMinutes, speed = factor) => ({
  ...oauth(id, 0.5, 0.5),
  slowDown: { factor, holdMs: 120_000, since: factor < 1 ? at(NOW - 10 * MINUTE) : null, speed, stretchMs: stretchMinutes * MINUTE, thresholdMs: 30 * MINUTE },
});
/**
 * A pool with the slow-down on, its members in the given order, each carrying the factor and the speed its account
 * serves.
 */
const slowPool = (accounts, over = {}) => ({
  members: accounts.map((a, i) => ({ accountId: a.id, factor: a.slowDown?.factor ?? null, priority: i, speed: a.slowDown?.speed ?? null })),
  slowDown: true,
  slowDownHoldSeconds: 120,
  slowDownStretchSeconds: 1_800,
  ...over,
});
const slowLine = (accounts, over = {}) => d.slowDownPreviewLine(d.slowDownPreview(slowPool(accounts, over), accounts));

test('the slow-down preview reads off, no slowed member, or the slowed members and the wait on the slowest, word for word', () => {
  const studio = slowedAccount('studio', 0.5, 42);
  const unslowed = (id) => slowedAccount(id, 1, 0);
  assert.equal(slowLine([studio], { slowDown: false }), 'Slow-down is off: no request is held.', 'the switch off holds nothing, whatever a member reads');
  assert.equal(slowLine([oauth('quiet', 0.5, 0.5)]), 'No member is slowed.', 'no member served a slow-down');
  assert.equal(slowLine([unslowed('calm'), unslowed('still')]), 'No member is slowed.', 'members read at full speed');
  assert.equal(slowLine([studio, unslowed('annex')]), '1 member is slowed: studio at 0.5x (42 min of 30 min). A session there waits its cycle times 1.0, up to 120 s.');
  assert.equal(
    slowLine([slowedAccount('studio', 0.5, 42, 1)]),
    '1 member is slowed: studio at 0.5x (42 min of 30 min). A session there waits its cycle times 1.0, up to 120 s.',
    'the factor is read, never the speed the holds realized, which reads 1 until a pin there has a cycle',
  );
  assert.equal(
    slowLine([slowedAccount('alder', 0.5, 42), slowedAccount('birch', 0.35, 55), unslowed('cedar')]),
    '2 members are slowed: alder at 0.5x (42 min of 30 min), birch at 0.35x (55 min of 30 min). A session on birch waits its cycle times 1.9, up to 120 s.',
    'the closing sentence reads the slowest member',
  );
  assert.equal(slowLine([studio], { slowDownHoldSeconds: 60, slowDownStretchSeconds: 9_000 }), '1 member is slowed: studio at 0.5x (42 min of 2 h 30 min). A session there waits its cycle times 1.0, up to 60 s.', "the threshold and the hold are the pool's");
  assert.equal(slowLine([slowedAccount('full', 0, 70)]), '1 member is slowed: full at 0x (1 h 10 min of 30 min). A session there waits the full 120 s.', 'at the ceiling a session waits the whole hold');
  const alder = slowedAccount('alder', 0.5, 42);
  const ghost = { ...slowPool([alder]), members: [{ accountId: 'alder', factor: 0.5, priority: 0, speed: 0.5 }, { accountId: 'ghost', factor: 0.4, priority: 1, speed: 1 }] };
  assert.equal(d.slowDownPreviewLine(d.slowDownPreview(ghost, [alder])), '2 members are slowed: alder at 0.5x (42 min of 30 min), ghost at 0.4x. A session on ghost waits its cycle times 1.5, up to 120 s.', 'a member whose account did not load counts by its own factor, its stretch unknown');
});

/**
 * A plan account as the accounts route serves it, its 7-day window reading `seven` and its Fable week `fable`, a Fable
 * week with no reading where none is named.
 */
const weekAccount = (id, seven, fable = null) => ({
  fableWindow: fable === null ? null : { ...win('7d_fable', 0.5, 5 * HOUR), utilization: fable },
  id,
  kind: 'oauth',
  label: id,
  planEndedAt: null,
  windows: [{ ...win('7d', 0.5, 5 * HOUR), utilization: seven }],
});
/** The weekly Preview over `accounts` at one priority, under a weekly ceiling of 90, each member's Fable line by id. */
const weeklyOf = (accounts, over = {}, lines = {}) =>
  d.weeklyPreview({ members: accounts.map((a) => ({ accountId: a.id, fableLine: lines[a.id] ?? null, priority: 0 })), migrateWhenSpent: true, protectFableAllowance: 'off', weeklyCeiling: 0.9, ...over }, accounts);

test('the weekly Preview names the member whose 7-day window reads at the weekly ceiling, and not the one a point under it', () => {
  assert.deepEqual(weeklyOf([weekAccount('at', 0.9), weekAccount('under', 0.89)]).atCeiling.map((m) => m.label), ['at']);
});

test('the weekly Preview names no member at the weekly ceiling where each reads under it, and the highest as the closest', () => {
  const preview = weeklyOf([weekAccount('low', 0.8), weekAccount('near', 0.89)]);
  assert.deepEqual([preview.atCeiling, preview.closest?.label], [[], 'near']);
});

test("the weekly Preview holds a member's 7-day room for Fable under its Fable line, and not at it", () => {
  // short's room of 20 points stands under its line of 25, and even's room of 25 equals its line. Half of each Fable
  // week left would read 40 points, so a Preview that worked its own figure off the reading would hold even too.
  const accounts = [weekAccount('even', 0.75, 0.2), weekAccount('short', 0.8, 0.2)];
  const preview = weeklyOf(accounts, { protectFableAllowance: 'steer' }, { even: 0.25, short: 0.25 });
  assert.deepEqual(preview.heldForFable.map((m) => m.label), ['short']);
});
