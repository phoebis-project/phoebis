import type { Account, Pool, ProtectFableAllowance } from '@/api/types';
import { noun, percentText, plural } from './format';
import { isPaidSource, minuteSpan, windowOf } from './quota';
import { speedWord } from './selection';
import { WINDOW_SHORT } from './windows';

export type SheddingPreset = 'balanced' | 'conservative' | 'custom' | 'fast';

/**
 * The store's default is `balanced`. A preset sets the cap, the average and the dwell, and never the load-shedding
 * switch, so picking one leaves the round on or off as it was.
 */
export const SHEDDING_PRESETS: Record<Exclude<SheddingPreset, 'custom'>, { burnAverageSeconds: number; shedCap: number; shedDwellSeconds: number }> = {
  balanced: { burnAverageSeconds: 1_800, shedCap: 0.5, shedDwellSeconds: 900 },
  conservative: { burnAverageSeconds: 3_600, shedCap: 0.3, shedDwellSeconds: 1_800 },
  fast: { burnAverageSeconds: 900, shedCap: 0.5, shedDwellSeconds: 600 },
};

export type FailoverPreset = 'balanced' | 'conservative' | 'custom' | 'fast';

/** balanced 16 and 60 s (the default), fast 8 and 20 s, conservative 16 and 120 s. */
export const FAILOVER_PRESETS: Record<Exclude<FailoverPreset, 'custom'>, { inFlightCap: number; retryInPlaceSeconds: number }> = {
  balanced: { inFlightCap: 16, retryInPlaceSeconds: 60 },
  conservative: { inFlightCap: 16, retryInPlaceSeconds: 120 },
  fast: { inFlightCap: 8, retryInPlaceSeconds: 20 },
};

// A share the store kept as a REAL can read back a rounding off the literal it was saved from.
const near = (a: number, b: number) => Math.abs(a - b) < 1e-9;

/** The first preset of the table whose values `same` accepts, else custom. */
const presetOf = <K extends string, V>(presets: Record<K, V>, same: (v: V) => boolean): K | 'custom' => (Object.keys(presets) as K[]).find((name) => same(presets[name])) ?? 'custom';

export function sheddingPresetOf(p: Pick<Pool, 'burnAverageSeconds' | 'shedCap' | 'shedDwellSeconds'>): SheddingPreset {
  return presetOf(SHEDDING_PRESETS, (v) => v.burnAverageSeconds === p.burnAverageSeconds && near(v.shedCap, p.shedCap) && v.shedDwellSeconds === p.shedDwellSeconds);
}

/** Both values must match a preset. Balanced and conservative differ in the retry-in-place bound alone. */
export function failoverPresetOf(p: Pick<Pool, 'inFlightCap' | 'retryInPlaceSeconds'>): FailoverPreset {
  return presetOf(FAILOVER_PRESETS, (v) => v.inFlightCap === p.inFlightCap && v.retryInPlaceSeconds === p.retryInPlaceSeconds);
}

/** Each member whose account loaded, with that account, in the order the Members group lists them: by priority, then
 *  by label. */
function loadedMembers<M extends { accountId: string; priority: number }>(members: M[], accounts: Account[]): { account: Account; member: M }[] {
  const byId = new Map(accounts.map((a) => [a.id, a]));
  return members
    .flatMap((member) => {
      const account = byId.get(member.accountId);
      return account === undefined ? [] : [{ account, member }];
    })
    .sort((a, b) => a.member.priority - b.member.priority || a.account.label.localeCompare(b.account.label));
}

/** The slow-down group's dry run, from the slow-down the routes serve on each member. */
export interface SlowDownPreview {
  holdSeconds: number;
  /** The pool's switch is off: no request is held. */
  off: boolean;
  /**
   * The members read at a factor under 1, in the order the Members group lists them. The stretch is null on a member
   * whose account did not load, which counts by the factor the pools route serves on it alone.
   */
  slowed: { factor: number; label: string; stretchMs: number | null }[];
  thresholdMs: number;
}

/**
 * The slow-down group's dry run, replayed from the data the routes serve: a loaded account reads the factor and the
 * stretch the router last read for it at a pinned selection, and a member whose account did not load reads the factor
 * the pools route serves on it. The threshold and the hold are the pool's as the dialog holds them.
 */
export function slowDownPreview(
  pool: Pick<Pool, 'slowDown' | 'slowDownHoldSeconds' | 'slowDownStretchSeconds'> & { members: { accountId: string; factor: number | null; priority: number }[] },
  accounts: Account[],
): SlowDownPreview {
  const thresholdMs = pool.slowDownStretchSeconds * 1_000;
  const byId = new Map(accounts.map((a) => [a.id, a]));
  const read = pool.members
    .map((m) => {
      const account = byId.get(m.accountId);
      if (account === undefined) return { factor: m.factor, label: m.accountId, priority: m.priority, stretchMs: null };
      const slowDown = account.slowDown ?? null;
      return { factor: slowDown?.factor ?? null, label: account.label, priority: m.priority, stretchMs: slowDown?.stretchMs ?? null };
    })
    .sort((a, b) => a.priority - b.priority || a.label.localeCompare(b.label));
  return {
    holdSeconds: pool.slowDownHoldSeconds,
    off: !pool.slowDown,
    slowed: read.flatMap(({ factor, label, stretchMs }) => (factor !== null && factor < 1 ? [{ factor, label, stretchMs }] : [])),
    thresholdMs,
  };
}

/**
 * The slow-down group's dry run in up to two sentences: the switch when it is off, or the members slowed with their
 * factors and stretches and the wait a session on the slowest member takes. A member that is not slowed reads a
 * stretch of 0, so a pool with none slowed has no nearest member to name.
 */
export function slowDownPreviewLine(preview: SlowDownPreview): string {
  if (preview.off) return 'Slow-down is off: no request is held.';
  const { slowed } = preview;
  if (slowed.length === 0) return 'No member is slowed.';
  const threshold = minuteSpan(preview.thresholdMs);
  const named = slowed.map(({ factor, label, stretchMs }) => `${label} at ${speedWord(factor)}${stretchMs === null ? '' : ` (${minuteSpan(stretchMs)} of ${threshold})`}`);
  // The first of the lowest factors, so a tie names the member listed first.
  const slowest = slowed.reduce((low, m) => (m.factor < low.factor ? m : low));
  const hold = `${preview.holdSeconds} s`;
  const head = `${plural(slowed.length, 'member')} ${noun(slowed.length, 'is', 'are')} slowed: ${named.join(', ')}.`;
  const who = slowed.length === 1 ? 'A session there' : `A session on ${slowest.label}`;
  // A factor of 0 is a window at its ceiling, where every held request waits the whole hold.
  const wait = slowest.factor > 0 ? `waits its cycle times ${(1 / slowest.factor - 1).toFixed(1)}, up to ${hold}` : `waits the full ${hold}`;
  return `${head} ${who} ${wait}.`;
}

/** A weekly window that the weekly ceiling binds: the 7-day window or the Fable week. */
type WeeklyWindow = '7d' | '7d_fable';

/** The weekly group's dry run, from the readings the routes serve on each member. */
export interface WeeklyPreview {
  /**
   * The members whose 7-day window or Fable week reads at or over a weekly ceiling under 1, each with those windows, in
   * the members' order. Empty at a ceiling of 1, which closes no member.
   */
  atCeiling: { label: string; windows: { used: number; window: WeeklyWindow }[] }[];
  ceiling: number;
  /**
   * With no member at a weekly ceiling under 1, the window that reads the highest under it, the first in the members'
   * order among equals. Null at a ceiling of 1, with a member at the ceiling and with no window to read.
   */
  closest: { label: string; used: number; window: WeeklyWindow } | null;
  /**
   * The members whose 7-day room, 1 less the 7-day reading, stands under their Fable line while the 7-day reading
   * stands under 1, in the members' order, whatever the pool's option, with the room and the Fable week left.
   */
  heldForFable: { fableLeft: number; label: string; room: number }[];
  migrate: boolean;
  protect: ProtectFableAllowance;
}

/** Whether a weekly reading stands at the weekly ceiling line: a ceiling under 1 and the reading at or over it. */
const atWeeklyCeiling = (used: number, ceiling: number): boolean => ceiling < 1 && used >= ceiling;

/**
 * Whether a 7-day reading stands at the Fable line that the pools route serves: a line at all, the reading under 1,
 * since at the 7-day wall the rules of a spent window decide, and the 7-day room under the line.
 */
const atFableLine = (week: number, fableLine: number | null): boolean => fableLine !== null && week < 1 && 1 - week < fableLine;

/**
 * The weekly group's dry run, replayed from the data the routes serve: each member's 7-day and Fable readings from the
 * accounts route, its `fableLine` from the pools route, and the weekly ceiling, Protect Fable allowance and Migrate
 * when spent as the dialog holds them. An API-key member and a usage-based seat stand at no line, as the router reads
 * them, and so does a member whose account did not load.
 */
export function weeklyPreview(
  pool: Pick<Pool, 'migrateWhenSpent' | 'protectFableAllowance' | 'weeklyCeiling'> & { members: { accountId: string; fableLine: number | null; priority: number }[] },
  accounts: Account[],
): WeeklyPreview {
  const listed = loadedMembers(pool.members, accounts).filter(({ account }) => !isPaidSource(account));
  const lined = pool.weeklyCeiling < 1;
  const atCeiling: WeeklyPreview['atCeiling'] = [];
  const heldForFable: WeeklyPreview['heldForFable'] = [];
  let closest: WeeklyPreview['closest'] = null;
  for (const { account, member } of listed) {
    const week = windowOf(account, '7d')?.utilization ?? null;
    const fable = windowOf(account, '7d_fable')?.utilization ?? null;
    const read = ([['7d', week], ['7d_fable', fable]] as const).flatMap(([window, used]) => (used === null ? [] : [{ used, window }]));
    if (lined) {
      const over = read.filter((w) => atWeeklyCeiling(w.used, pool.weeklyCeiling));
      if (over.length > 0) atCeiling.push({ label: account.label, windows: over });
      for (const w of read) if (w.used < pool.weeklyCeiling && (closest === null || w.used > closest.used)) closest = { label: account.label, ...w };
    }
    if (week !== null && fable !== null && atFableLine(week, member.fableLine)) heldForFable.push({ fableLeft: 1 - fable, label: account.label, room: 1 - week });
  }
  return { atCeiling, ceiling: pool.weeklyCeiling, closest: atCeiling.length === 0 ? closest : null, heldForFable, migrate: pool.migrateWhenSpent, protect: pool.protectFableAllowance };
}

/**
 * The weekly group's dry run in up to five sentences: under a ceiling below 1 the members at it, or the one closest to
 * it, then under Off that the option moves nothing and the members it would hold, else the members that hold their
 * 7-day room for Fable and what that does to the other models' sessions, then the refusal under Refuse.
 */
export function weeklyPreviewLine(preview: WeeklyPreview): string {
  const sentences: string[] = [];
  const reading = (window: WeeklyWindow, used: number) => `${WINDOW_SHORT[window]} ${percentText(used)}`;
  if (preview.ceiling < 1) {
    const n = preview.atCeiling.length;
    const { closest } = preview;
    const nearest = closest === null ? '' : `: the closest is ${closest.label}, ${reading(closest.window, closest.used)}`;
    const members = preview.atCeiling.map((m) => `${m.label} (${m.windows.map((w) => reading(w.window, w.used)).join(', ')})`).join(', ');
    sentences.push(n === 0 ? `No member stands at the weekly ceiling${nearest}.` : `${plural(n, 'member')} ${noun(n, 'stands', 'stand')} at the weekly ceiling: ${members}.`);
  }
  const held = preview.heldForFable;
  const n = held.length;
  if (preview.protect === 'off') {
    sentences.push('Protect Fable allowance is off: nothing moves or is refused for Fable.');
    if (n > 0) sentences.push(`${plural(n, 'member')} ${noun(n, 'holds', 'hold')} less 7-day room than half ${noun(n, 'its', 'their')} Fable week left: ${held.map((m) => m.label).join(', ')}.`);
    return sentences.join(' ');
  }
  if (n === 0) {
    sentences.push('No member holds its 7-day room for Fable.');
  } else {
    const members = held.map((m) => `${m.label} (${WINDOW_SHORT['7d']} ${percentText(m.room)} left, ${WINDOW_SHORT['7d_fable']} ${percentText(m.fableLeft)} left)`).join(', ');
    const own = noun(n, 'its', 'their');
    sentences.push(`${plural(n, 'member')} ${noun(n, 'holds', 'hold')} ${own} 7-day room for Fable: ${members}.`);
    const sessions = preview.migrate ? `${own} sessions of other models move where another member can take them` : `${own} sessions stay, since Migrate when spent is off`;
    sentences.push(`${noun(n, 'It takes', 'They take')} no new session of another model, and ${sessions}.`);
  }
  if (preview.protect === 'refuse') sentences.push('A request of another model is refused where no member can take it.');
  return sentences.join(' ');
}
