// The window test that the pools route's members, the routing log's records and the sessions route's pinned rows share.
// It stands below their modules, since the operations, which hold the rows' runway, import the pools and the routing
// log imports both.
import type { Pool } from '@/api/types';
import { factorOf, inBand, pricedWindow, withRegime } from '@/lib/costs';
import { TABLES } from './samples';
import { HOUR, startOfHour } from './time';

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
 * The line that closes a member to a request judged in `judged`: the ceiling line first, then the Fable line, as the
 * router's `line_on` reads them. `week` and `fable` are the two windows' used shares, null where none is read.
 */
export function lineOn(
  pool: Pick<Pool, 'protectFableAllowance' | 'weeklyCeiling'>,
  judged: string,
  week: number | null,
  fable: number | null,
): LineWord | null {
  if (week === null) return null;
  if (lineBinds('at_ceiling', pool, judged) && ceilingStandingOf(week, pool.weeklyCeiling) === 'at') return 'at_ceiling';
  if (fable === null || !lineBinds('fable_reserved', pool, judged)) return null;
  return fableLineOf(week, fable)?.standing === 'at' ? 'fable_reserved' : null;
}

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
  const week = readings.seven_day?.utilization ?? null;
  if ((readings.five_hour?.utilization ?? 0) >= 1 || (week ?? 0) >= 1) return false;
  return lineOn(pool, judged, week, readings.seven_day_fable?.utilization ?? null) === null;
}

/** The ladder's rungs from the best: the words of a landing's `ladder` fact. */
export const LADDER = ['fits', 'rewrite_only', 'least_bad', 'ending', 'every'];

/**
 * The rung a member's verdict stands on, a member read no fit for among the fitting ones. Each rung ahead of the last
 * takes only a member that holds allowance, so one with none left stands on the last whatever its verdict.
 */
export const rungOf = (verdict: string | null, holds: boolean): string => (holds ? (verdict ?? 'fits') : 'every');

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

/** One plan window's reading for a request with `rewrite` and `burns` on it: whether the rewrite lands under the
 *  window's ceiling, the runway to the ceiling or to a move's line under it, the runway to 1.0, and whether the window
 *  holds no allowance. */
interface WindowFit {
  lands: boolean;
  runwayMs: number | null;
  spent: boolean;
  wallRunwayMs: number | null;
}

/**
 * The instant a window's projection runs to, and what set it, as the router's `horizon_of` reads them: the 5-hour
 * window's reset, or five hours out where no reset is read, and the earlier of five hours out and the reset on a weekly
 * window, each no later than the account's end. A reset or an end discards the quota left at it, so either bounds the
 * horizon at the wall, a tie with the five-hour bound included, and the five-hour bound alone at the span.
 */
export function horizonOf(name: string, resetsAt: string | null, end: number | null, at: number): { at: number; bound: 'span' | 'wall' } {
  const reset = resetsAt === null ? null : Date.parse(resetsAt);
  const span = at + 5 * HOUR;
  const byReset = reset !== null && (name === 'five_hour' || reset <= span);
  const horizon = byReset ? reset : span;
  const byEnd = end !== null && end <= horizon;
  return { at: Math.max(at, byEnd ? end : horizon), bound: byReset || byEnd ? 'wall' : 'span' };
}

/** A window's prediction: its reading with the bookings on it. */
export const predictedOf = (reading: { reserved: number | null; utilization: number }): number => reading.utilization + (reading.reserved ?? 0);

/** A burn on a window: the share an hour that it takes at the instant of the read, and the regime of the clients that
 *  burn it, null for the base. */
interface WindowBurn {
  rate: number;
  regime: string | null;
}

/** The instant of a read and the horizon of the window that it reads, with the window's wire key. */
interface WindowSpan {
  at: number;
  horizon: number;
  window: string;
}

/** The rate of a window's burns, summed, from an instant to the next piece's, and on without end in the last piece. */
interface BurnPiece {
  from: number;
  rate: number;
}

/**
 * The sum of `burns` over the span, cut at each edge of the peak band ahead of the horizon, as the router's
 * `band_segments` cuts it. A burn keeps its rate where the band stands as it does at the read. On the other side of an
 * edge it goes on at its rate times the band's weight for its regime inside the band, or over that weight outside it.
 * The band opens and closes on the hour, so the walk reads the whole hours alone.
 */
function piecesOf(burns: readonly WindowBurn[], { at, horizon, window }: WindowSpan): BurnPiece[] {
  const weighed = burns.map(({ rate, regime }) => ({ rate, weight: factorOf(withRegime(TABLES, regime), window, true) }));
  const rate = weighed.reduce((sum, burn) => sum + burn.rate, 0);
  const pieces = [{ from: at, rate }];
  if (weighed.every((burn) => burn.weight === 1)) return pieces;
  const insideAtRead = inBand(TABLES, at) === true;
  const across = weighed.reduce((sum, burn) => sum + (insideAtRead ? burn.rate / burn.weight : burn.rate * burn.weight), 0);
  let inside = insideAtRead;
  for (let hour = startOfHour(at) + HOUR; hour < horizon; hour += HOUR) {
    if ((inBand(TABLES, hour) === true) === inside) continue;
    inside = !inside;
    pieces.push({ from: hour, rate: inside === insideAtRead ? rate : across });
  }
  return pieces;
}

/** The share that `burns` add to the window over the span, as the router's `Banded::increase` sums its pieces. */
export function increaseOf(burns: readonly WindowBurn[], span: WindowSpan): number {
  const pieces = piecesOf(burns, span);
  const endOf = (i: number) => pieces[i + 1]?.from ?? span.horizon;
  return pieces.reduce((sum, { from, rate }, i) => sum + (rate * (endOf(i) - from)) / HOUR, 0);
}

/**
 * The milliseconds from the first piece's start until the pieces add up to `room`, null where the last one burns
 * nothing, as the router's `Banded::time_to` solves them. Like the router it rounds once, on the time ahead of the
 * piece and the time inside it together.
 */
function timeTo(pieces: readonly BurnPiece[], room: number): number | null {
  let left = room;
  for (const [i, { from, rate }] of pieces.entries()) {
    const next = pieces.at(i + 1);
    const adds = next === undefined ? Number.POSITIVE_INFINITY : (rate * (next.from - from)) / HOUR;
    if (rate > 0 && adds >= left) return Math.round(from - pieces[0].from + (left / rate) * HOUR);
    left -= adds;
  }
  return null;
}

/**
 * An account's own burn an hour on `window`. The 5-hour window reads the demand, the burn over the account's speed, so
 * a slowed account's holds lend it no room. It reads the burn itself where no slow-down stands.
 */
export const ownRateOf = (window: string, demand: number | null, burn: number | null | undefined): number => (window === 'five_hour' && demand !== null ? demand : (burn ?? 0));

/**
 * Each runway is the time until the prediction with the rewrite, rising at the sum of `burns` as the peak band weighs
 * them up to the horizon of `span`, reaches its line: zero where it stands there already and unbounded with no burn, as
 * the router's `time_to` reads it. A move's runway reads to a `line` under the ceiling, while its rewrite is tested
 * against the ceiling itself.
 */
export function windowFitOf(
  reading: { reserved: number | null; utilization: number },
  ceiling: number,
  rewrite: number,
  burns: readonly WindowBurn[],
  span: WindowSpan,
  line = ceiling,
): WindowFit {
  const predicted = predictedOf(reading);
  const pieces = piecesOf(burns, span);
  const runwayTo = (end: number) => (predicted + rewrite >= end ? 0 : timeTo(pieces, end - predicted - rewrite));
  return { lands: predicted + rewrite < ceiling, runwayMs: runwayTo(line), spent: reading.utilization >= 1, wallRunwayMs: runwayTo(1) };
}

/**
 * A window's two runways off the fit that `windowFitOf` read over the same span, to its line and to 1.0, each short
 * where it ends before the span's horizon, past its reset where it ends after the window's `reset`, as the router's
 * `passes_reset` reads it, and none where it is unbounded.
 */
export function runwaysOf(read: WindowFit, { at, horizon, window }: WindowSpan, reset: string | null): { ceiling: Runway | null; wall: Runway | null } {
  const span = horizon - at;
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
 * moved back by the stretch threshold, and none where that instant does not lie ahead of `read.at`. The demand keeps its
 * rate across an edge of the peak band. The story writes the stretch, the demand and the threshold by hand at one rate,
 * and a projection that the band weighs would contradict them.
 */
export function stretchProjectionOf(read: { at: number; demand: number; horizon: number; utilization: number }, thresholdMs: number): number | null {
  const until = read.horizon - thresholdMs;
  return until <= read.at ? null : read.utilization + read.demand * ((until - read.at) / HOUR);
}
