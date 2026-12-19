// The window test that the routing log's records and the pools route's members share. It stands below both modules,
// since the routing log imports the pools.
import type { Pool } from '@/api/types';
import { pricedWindow } from '@/lib/costs';
import { TABLES } from './samples';
import { HOUR } from './time';

/**
 * A fresh session's burn per hour: the pool's warm pins' median as the story's hour reads it. The drawn day's
 * decisions read no burn at all, so they book the rewrite alone.
 */
export const PRIOR_BURN: Record<string, number> = { five_hour: 0.01, seven_day: 0.0012, seven_day_fable: 0.0024 };

/** The pool setting that holds a window's own ceiling, by the window's wire key. */
export const ceilingSettingOf = (window: string): 'five_hour_ceiling' | 'weekly_ceiling' => (window === 'five_hour' ? 'five_hour_ceiling' : 'weekly_ceiling');

const CEILING_FIELD = { five_hour_ceiling: 'fiveHourCeiling', weekly_ceiling: 'weeklyCeiling' } as const;

/** A window's own ceiling on a pool by its wire key. */
export const ceilingOn = (pool: Pick<Pool, 'fiveHourCeiling' | 'weeklyCeiling'>, window: string): number => pool[CEILING_FIELD[ceilingSettingOf(window)]];

/** The two lines by their words, in the order the router reads them. */
export const LINES = ['at_ceiling', 'fable_reserved'] as const;
export type LineWord = (typeof LINES)[number];
export const isLineWord = (word: string | null): word is LineWord => LINES.some((line) => line === word);

/**
 * Whether a line binds a request judged in `judged` on the pool: a ceiling under 1.0, or an option other than `off`.
 */
export const lineBinds = (line: LineWord, pool: Pick<Pool, 'protectFableAllowance' | 'weeklyCeiling'>, judged: string): boolean =>
  line === 'at_ceiling' ? pool.weeklyCeiling < 1 : pool.protectFableAllowance !== 'off' && judged === 'seven_day';

/**
 * Whether Pace holds the whole figure of the Fable line on a member, as the router's `pace_figures` reads it: the line
 * binds a request judged in `judged` on the pool, and the member is `open`, holding allowance for the request with no
 * line closing it. Each other member holds the forecast of its Fable use.
 */
export const figureHeld = (pool: Pick<Pool, 'protectFableAllowance' | 'weeklyCeiling'>, judged: string, open: boolean): boolean =>
  lineBinds('fable_reserved', pool, judged) && open;

/**
 * Whether a member whose plan windows read `readings`, by wire key, is open to a request judged in `judged` on the
 * pool: its 5-hour and 7-day windows hold allowance, and neither line stands at its 7-day reading. It reads the
 * utilization of each reading, and an absent reading as none.
 */
export function openOn(
  pool: Pick<Pool, 'protectFableAllowance' | 'weeklyCeiling'>,
  judged: string,
  readings: Readonly<Record<string, { utilization: number } | undefined>>,
): boolean {
  if ((readings.five_hour?.utilization ?? 0) >= 1) return false;
  const week = readings.seven_day?.utilization;
  if (week === undefined) return true;
  if (week >= 1 || (lineBinds('at_ceiling', pool, judged) && ceilingStandingOf(week, pool.weeklyCeiling) === 'at')) return false;
  const fable = readings.seven_day_fable?.utilization;
  return fable === undefined || !lineBinds('fable_reserved', pool, judged) || fableLineOf(week, fable)?.standing !== 'at';
}

/** The ladder's rungs from the best: the words of a landing's `ladder` fact. */
export const LADDER = ['fits', 'rewrite_only', 'least_bad', 'ending', 'every'];

/**
 * The rung a member's verdict stands on, a member read no fit for among the fitting ones. A `least_bad` or winding-down
 * member with no allowance left stands on the last rung alone.
 */
export const rungOf = (verdict: string | null, holds: boolean): string => (verdict === null ? 'fits' : verdict === 'fits' || verdict === 'rewrite_only' || holds ? verdict : 'every');

/** How far under a line a reading keeps a close that a selection noted, the router's `SPENT_MARGIN`. */
export const LINE_MARGIN = 0.02;

/** Where a reading stands against a line: at it, under it by the margin or less, or under it by more. */
export type LineStanding = 'at' | 'within' | 'past';

/**
 * Where a weekly window's prediction stands against the pool's `weekly_ceiling`, as the router's `ceiling_standing`.
 */
export const ceilingStandingOf = (prediction: number, ceiling: number): LineStanding => (prediction >= ceiling ? 'at' : prediction >= ceiling - LINE_MARGIN ? 'within' : 'past');

/**
 * The figure of the Fable line, as the router's `fable_figure`: the cost model's week factor of the Fable week times
 * the Fable week left, and none under a cost model with no factor.
 */
export const fableFigureOf = (fableUtilization: number): number | null => {
  const factor = pricedWindow(TABLES, 'seven_day_fable')?.divisor ?? null;
  return factor === null ? null : factor * Math.max(0, 1 - fableUtilization);
};

/**
 * Where the 7-day prediction stands against the Fable line's figure, as the router's `fable_standing`: at the line
 * where the room is under the figure, strictly, and none at the 7-day wall, where the rules of a spent window decide.
 */
export function fableStandingOf(week: number, figure: number): LineStanding | null {
  const room = 1 - week;
  if (week >= 1) return null;
  return room < figure ? 'at' : room < figure + LINE_MARGIN ? 'within' : 'past';
}

/**
 * The Fable line off a Fable week's reading, and where the 7-day prediction `week` stands against it, none where
 * `fableFigureOf` answers no figure. The standing is none at the 7-day wall, as `fableStandingOf` answers it.
 */
export function fableLineOf(week: number, fableUtilization: number): { figure: number; standing: LineStanding | null } | null {
  const figure = fableFigureOf(fableUtilization);
  return figure === null ? null : { figure, standing: fableStandingOf(week, figure) };
}

/** A bounded runway on a window, and whether it ends short of the window's horizon. */
export interface Runway {
  /** Whether the runway ends past its window's reset, which takes the line away first. False with no reset. */
  pastReset: boolean;
  runway: number;
  short: boolean;
  window: string | null;
}

/** One plan window's reading for a request with `rewrite` and `burn` on it: whether the rewrite lands under the
 *  window's ceiling, the runway to the ceiling, the runway to 1.0, and whether the window holds no allowance. */
interface WindowFit {
  lands: boolean;
  runwayMs: number | null;
  spent: boolean;
  wallRunwayMs: number | null;
}

/** A window's prediction: its reading with the bookings on it. */
export const predictedOf = (reading: { reserved: number | null; utilization: number }): number => reading.utilization + (reading.reserved ?? 0);

/**
 * Each runway is the time until the prediction with the rewrite, rising at `burn`, reaches its line: zero where it
 * stands there already and unbounded with no burn, as the router's `time_to` reads it.
 */
export function windowFitOf(reading: { reserved: number | null; utilization: number }, ceiling: number, rewrite: number, burn: number): WindowFit {
  const predicted = predictedOf(reading);
  const runwayTo = (line: number) => (predicted + rewrite >= line ? 0 : burn <= 0 ? null : Math.round(((line - predicted - rewrite) / burn) * HOUR));
  return { lands: predicted + rewrite < ceiling, runwayMs: runwayTo(ceiling), spent: reading.utilization >= 1, wallRunwayMs: runwayTo(1) };
}

/**
 * A window's two runways off its fit read at `at`, to the ceiling and to 1.0, each short where it ends before the
 * window's `horizon`, past its reset where it ends after the window's `reset`, as the router's `passes_reset` reads it,
 * and none where it is unbounded.
 */
export function runwaysOf(read: WindowFit, window: string, horizon: string, reset: string | null, at: number): { ceiling: Runway | null; wall: Runway | null } {
  const span = Date.parse(horizon) - at;
  const resetSpan = reset === null ? null : Date.parse(reset) - at;
  const of = (ms: number | null): Runway | null => (ms === null ? null : { pastReset: resetSpan !== null && ms > resetSpan, runway: ms, short: ms < span, window });
  return { ceiling: of(read.runwayMs), wall: of(read.wallRunwayMs) };
}

/**
 * The binding window among `runways`, as the router's `binding_of` picks it for the rank and the displayed pair alike:
 * the shortest runway of those short of their horizon, else the shortest of all.
 */
export function bindingOf(runways: Runway[]): Runway | undefined {
  const shortest = (list: Runway[]) => [...list].sort((a, b) => a.runway - b.runway)[0];
  return shortest(runways.filter((b) => b.short)) ?? shortest(runways);
}

/** The pair a row states among `runways`: `bindingOf` over those that do not pass their window's reset, and none
 *  where every one of them does. */
export function shownOf(runways: Runway[]): Runway | undefined {
  return bindingOf(runways.filter((r) => !r.pastReset));
}

/**
 * The 5-hour window's projection under the slow-down: the utilization and the demand's rise to the window's horizon
 * moved back by the stretch threshold, and none where that instant does not lie ahead of `read.at`.
 */
export function stretchProjectionOf(read: { at: number; demand: number; horizon: number; utilization: number }, thresholdMs: number): number | null {
  const until = read.horizon - thresholdMs;
  return until <= read.at ? null : read.utilization + read.demand * ((until - read.at) / HOUR);
}
