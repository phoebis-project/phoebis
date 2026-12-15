import type { Account, MemberEligibility, Pool, PoolPin, ProtectFableAllowance, RateLimitWindow } from '@/api/types';
import { groupInto } from './counts';
import { byteOrder, instant, noun, percentText, plural } from './format';
import { openMark, pinTtlMs } from './keepalive';
import { endOf, flagOf, isPaidSource, largestShare, minuteSpan, windowOf } from './quota';
import { speedWord, windingDown } from './selection';
import { compareFigures } from './sort';
import { HOUR } from './time';
import { WINDOW_SHORT, windowKeyId } from './windows';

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

/** The share of a round's burn sum that its marks leave on the account's unmarked priced pins, as the router's. */
export const SHED_MARK_SHARE = 0.1;

/** The burn averages after which a decayed burn reads zero, as the router's. */
const BURN_DECAY_CUTOFF_AVERAGES = 30;

/**
 * The words a round that marks nothing answers, in the router's order: a walked pin's `no_runway` and `sliver`, a
 * left-out pin's `off_window`, `ended`, `account_bound` and `no_burn`, then a walked pin's `unpriced`, `last_pin` and
 * `standing`.
 */
export const SHED_CAUSES = ['no_runway', 'sliver', 'off_window', 'ended', 'account_bound', 'no_burn', 'unpriced', 'last_pin', 'standing'] as const;
type ShedCause = (typeof SHED_CAUSES)[number];
const firstCause = (read: readonly (ShedCause | null)[]): ShedCause | null => SHED_CAUSES.find((c) => read.includes(c)) ?? null;

/**
 * The round's marking rule, the mirror of the router's walk: pins in the round's order with their burns on the round's
 * window, walked until the removed burn reaches `target`, none for a zero target. Each position reads the router's
 * tests in its order. A pin under a standing mark is a move pending, so its burn counts as removed and it reads
 * `standing`. Past a met target, and at a pin flagged `pastCold`, a warm pin under `never` behind the cold ones, the
 * walk reads nothing. An unpriced pin reads `unpriced` and is never marked. At a priced pin the pick reads each pin
 * from the position on that covers the rest: the guard first, so a pin the guard keeps reads `last_pin` and never
 * `no_runway`, then its runway, so a pin with none reads `no_runway`, and the covering pin with runway whose move
 * costs the least is marked, the first in the order among equals, and the walk stops. With no pick the pin at the
 * position reads `sliver` under `SHED_MARK_SHARE` of the rest, `last_pin` where the guard refuses it, `no_runway` with
 * no runway, and is marked otherwise.
 *
 * The guard refuses a mark that would leave the walk's other priced pins, neither marked nor under a standing mark,
 * under `SHED_MARK_SHARE` of the walk's priced burn sum. A burn with no price is unknown and not none, so an unpriced
 * pin of the walk that stands unmarked and under no mark turns the guard off. A mark only takes a pin out of the burn
 * the guard counts as staying, so a refusal stands for the whole walk, while an allowance is asked again behind each
 * mark. A covering pin with no runway is never marked, so its word is read once, at the walk's end and only where no
 * mark landed. A walk that marks nothing answers the first word of `SHED_CAUSES` that one of its pins read, and null
 * where none read one. It answers null where a mark lands and where the target reads zero or less.
 */
function shedMarks(
  ordered: { burn: number | null; cost: number; id: number; pastCold: boolean; runway: boolean; standing: boolean }[],
  target: number,
): { marks: number[]; quiet: ShedCause | null } {
  type Pin = (typeof ordered)[number];
  const marks: number[] = [];
  if (Number.isNaN(target) || target <= 0) return { marks, quiet: null };
  const sum = ordered.reduce((n, pin) => n + (pin.burn ?? 0), 0);
  const unpricedStays = ordered.some((pin) => pin.burn === null && !pin.standing);
  // A standing mark is a move pending, so its burn counts as removed before the walk marks anything else.
  let removed = ordered.reduce((n, pin) => n + (pin.standing ? (pin.burn ?? 0) : 0), 0);
  // The guard sums the pins that stay, as the router does, since the round's sum less what leaves can round under a
  // floor those pins reach exactly.
  const refused = (candidate: Pin) => !unpricedStays && ordered.filter((q) => q !== candidate && !q.standing && !marks.includes(q.id)).reduce((n, q) => n + (q.burn ?? 0), 0) < SHED_MARK_SHARE * sum;
  // The pick asks the guard about a covering pin at each later position. No burn is negative, so a mark can turn an
  // allowance into a refusal and never the other way.
  const refusals = new Set<Pin>();
  const allowances = new Set<Pin>();
  const refusedOf = (candidate: Pin): boolean => {
    if (refusals.has(candidate)) return true;
    if (allowances.has(candidate)) return false;
    const answer = refused(candidate);
    (answer ? refusals : allowances).add(candidate);
    return answer;
  };
  // By position, as the router keeps them: a later position's pick reads a covering pin again.
  const words: (ShedCause | null)[] = ordered.map(() => null);
  // With no mark the rest stays what it was, so a covering pin with no runway reads one word at every position.
  const unrouted = new Set<number>();
  let met = false;
  for (const [index, pin] of ordered.entries()) {
    if (pin.standing) {
      words[index] = 'standing';
      continue;
    }
    // An indivisible pin may carry the removed burn past the target, and the round stops there.
    if (met || removed >= target || pin.pastCold) continue;
    // An unpriced burn moves the removed sum nowhere, so marking the pin would shed a session on a guess.
    if (pin.burn === null) {
      words[index] = 'unpriced';
      continue;
    }
    const rest = target - removed;
    // A pin is indivisible, so once one from here on covers the rest, the cheapest such move meets the target.
    let pick: { burn: number; cost: number; id: number } | null = null;
    for (const [k, q] of ordered.entries()) {
      if (k < index || q.burn === null || q.burn < rest || q.standing || q.pastCold) continue;
      if (!q.runway) {
        unrouted.add(k);
        continue;
      }
      words[k] = refusedOf(q) ? 'last_pin' : null;
      if (words[k] === null && (pick === null || q.cost < pick.cost)) pick = { burn: q.burn, cost: q.cost, id: q.id };
    }
    if (pick !== null) {
      marks.push(pick.id);
      allowances.clear();
      removed += pick.burn;
      met = true;
    } else if (pin.burn < SHED_MARK_SHARE * rest) {
      // A pin under the floor relieves too little of the rest to be worth its move, so it stays.
      words[index] = 'sliver';
    } else if (pin.burn < rest) {
      // The guard refuses this pin alone: a later pin's smaller mark may still leave a tenth on the account.
      if (refusedOf(pin)) words[index] = 'last_pin';
      else if (!pin.runway) words[index] = 'no_runway';
      else {
        marks.push(pin.id);
        allowances.clear();
        removed += pin.burn;
      }
    }
  }
  if (marks.length > 0) return { marks, quiet: null };
  for (const k of unrouted) words[k] = refusedOf(ordered[k]) ? 'last_pin' : 'no_runway';
  return { marks, quiet: firstCause(words) };
}

/**
 * A pin's served burn decayed on from `burnAt`, the instant the route decayed it to, to `now`, as the router's average
 * decays between folds, and 0 once `burnAt` lies more than `BURN_DECAY_CUTOFF_AVERAGES` averages before `now`, the
 * router's cutoff. The route already serves 0 past the cutoff at its read, so this holds the router's rule over the
 * span from the read to `now`, and over an older instant a reader hands it. A burn with no instant reads as served.
 * Without the fold's instant, which the route does not serve, its 0 can come later than the router's by the fold's age
 * at the read.
 */
function burnDecayed(burn: number, burnAt: string | null, now: number, windowMs: number): number {
  if (burnAt === null) return burn;
  const span = now - Date.parse(burnAt);
  if (span > BURN_DECAY_CUTOFF_AVERAGES * Math.max(windowMs, 1)) return 0;
  // An instant after `now` (another clock) decays nothing rather than growing the burn.
  return burn * Math.exp(-Math.max(span, 0) / Math.max(windowMs, 1));
}

/**
 * The 5-hour window's start: the reset less five hours while the reset is ahead, the reset itself once it has passed
 * with no new one, null with no reset.
 */
const windowStart = (w: RateLimitWindow, now: number): number | null => {
  if (w.resetsAt === null) return null;
  const reset = Date.parse(w.resetsAt);
  return reset > now ? reset - 5 * HOUR : reset;
};

/** A plan window a session draws: the shared windows, then the week. The round's trigger reads the 5-hour one alone. */
export type ShedWindow = '5h' | '7d' | '7d_fable';
const PLAN_WINDOWS: ShedWindow[] = ['5h', '7d', '7d_fable'];
const SHARED_WINDOWS: ShedWindow[] = PLAN_WINDOWS.slice(0, 2);
/** A session's `burnWindow` under any of its spellings as a plan window, an unknown key as none. */
const burnWindowOf = (key: string | null): ShedWindow | null => {
  const id = windowKeyId(key ?? '');
  return PLAN_WINDOWS.find((w) => w === id) ?? null;
};

/**
 * The router's `MODEL_WINDOWS`: a model whose id names the Fable family draws the 7-day Fable window beside the two
 * shared windows.
 */
const drawsFable = (model: string | null) => (model ?? '').toLowerCase().includes('fable');
const windowsOf = (model: string | null): ShedWindow[] => (drawsFable(model) ? PLAN_WINDOWS : SHARED_WINDOWS);

/** A window's ceiling by the router's arm: the 5-hour ceiling for the 5-hour window, the weekly one for the 7-day
 *  window and each model week. */
const ceilingOf = (pool: Pick<Pool, 'fiveHourCeiling' | 'weeklyCeiling'>, id: string): number => (id === '5h' ? pool.fiveHourCeiling : pool.weeklyCeiling);
/** The line the round tests a 5-hour projection against: the wall where the window's reset or the account's end sets
 *  the horizon, the 5-hour ceiling otherwise. */
const lineOf = (pool: Pick<Pool, 'fiveHourCeiling'>, resetAt: number | null, endAt: number | null, horizon: number, now: number): number =>
  (resetAt !== null && resetAt > now) || (endAt !== null && endAt <= horizon) ? 1 : pool.fiveHourCeiling;

/**
 * Whether a paid source, an API-key account or a usage-based seat, has room for a moved session: its worst live bucket
 * under 1.0, since a bucket refills within its minute, or no live bucket at all. Its live buckets are its `rpm:`,
 * `itpm:` and `otpm:` ones whose reset is ahead, or which carry none and were read within the minute, as the router's
 * `worst_bucket` reads them. A bucket with no share is one the router holds no reading of, so it takes no part.
 */
const bucketRoom = (a: Account, now: number) =>
  (largestShare(a.windows.filter((w) => /^(rpm|itpm|otpm):/.test(w.id) && (w.resetsAt === null ? now - Date.parse(w.observedAt) < 60_000 : Date.parse(w.resetsAt) > now))) ?? 0) < 1;

/** A member whose 5-hour projection crosses the round's line. */
export interface ShedHot {
  /** The burn a round removes to land the projection on its line at the horizon, in the window's share an hour. */
  excess: number;
  horizon: number;
  id: string;
  label: string;
  projection: number;
  window: ShedWindow;
}

/** A member whose 5-hour window is under the round's age hold: the window's age and the hold, both in milliseconds. */
export interface ShedHeld { ageMs: number; holdMs: number; id: string; label: string }

type RoundReason = { label: string; quiet: ShedCause | 'warm' };

export interface ShedPreview {
  /**
   * With no member over its line, the 5-hour window that projects the highest, the first in the members' order among
   * equals. Null with none to read. A 5-hour window under the hold is out of the reading, so the nearest is among the
   * windows a round would read.
   */
  closest: { horizon: number; label: string; projection: number; window: ShedWindow } | null;
  /** The excess the marks take off, in share an hour, each member's in the share of the window that fired it. */
  covered: number;
  /** The members whose 5-hour window projects over the round's line under the hold and is not spent, in the members'
   *  order. */
  held: ShedHeld[];
  /** The members over the round's line, in the order the Members group lists them. */
  hot: ShedHot[];
  /** The members that `held`, `unknown` or `unsaved` names, each once by its id, since two accounts can share a
   *  label. */
  named: number;
  /** The pool's switch is off: no round runs, whatever the projection reads. */
  off: boolean;
  /**
   * Why the rounds the members' windows fire mark nothing, read as one round: the first word of `SHED_CAUSES` that a
   * walked pin of a round read. With none, `warm` where a walked pin burns and each walked pin that burns is warm
   * under `never`. Then the first word, in the same order, that a left-out pin carries on a round that walked no pin,
   * a pin on the fast lane naming none. Then `unpriced`, the router's own fallback. Null where the switch is off, where
   * no member is over its line and where a round marks a session. Each round reads its own word by the same rule, and
   * where those words differ `rounds` names them.
   */
  quiet: ShedCause | 'warm' | null;
  /** The members the pass read: each member whose account loaded, but an API-key one, which no round reads. */
  reached: number;
  /**
   * The rounds the members' windows fire, one entry per member in the members' order with its round's word, where none
   * marks a session and their words differ. Empty otherwise, where `quiet` alone gives the reason.
   */
  rounds: RoundReason[];
  sessions: number;
  /** The members whose stretch round the served figures cannot predict under the form's edited threshold, in the
   *  members' order: the 5-hour horizon less that threshold lies ahead, the 5-hour window is neither under the hold nor
   *  spent, and no raised threshold stands over a stored figure at or under the 5-hour ceiling. The preview reads no
   *  window for them and marks nothing. */
  unknown: string[];
  /** The members whose stretch round waits for the pool's save, in the members' order: the form turns the slow-down on
   *  over a pool saved with none or not saved yet, so no account serves a stretch figure, the 5-hour projection passes
   *  the 5-hour ceiling, the 5-hour horizon less the form's threshold lies ahead, and the 5-hour window is neither
   *  under the hold nor spent. The preview reads no window for them and marks nothing. */
  unsaved: string[];
  warm: number;
}

/** A pool pin as a round walks it, its own mark standing where the mark names the pin's account. */
type RoundPin = PoolPin & { standing: boolean };
/** A window as the trigger tests it: its projection against the line at the horizon, the burn a round scales by, and
 *  the speed a round there divides each pin's burn by. */
type WindowRead = { burn: number | null; horizon: number; id: ShedWindow; line: number; projection: number; speed: number };
/** The words the router's predicates leave a pin out of a round under, in the order it tests them. */
type LeftOut = 'account_bound' | 'ended' | 'fast_lane' | 'off_window';
/**
 * The word the router's predicates leave `p` out of a round on `fired` under, the first that holds, null for a pin the
 * round walks: a pin on the fast lane, a pin whose model does not draw the fired window, an ended pin and a pin that
 * holds state on its account.
 */
const leftOutAs = (p: Pick<PoolPin, 'accountBound' | 'ended' | 'fast' | 'model'>, fired: { id: ShedWindow }): LeftOut | null => {
  if (p.fast) return 'fast_lane';
  if (!windowsOf(p.model).includes(fired.id)) return 'off_window';
  if (p.ended) return 'ended';
  return p.accountBound ? 'account_bound' : null;
};

/**
 * The shedding round's dry run on the 5-hour window, replayed from the data the routes serve. Each member's served
 * 5-hour projection is read at its served horizon, and a window over the round's line fires its round: the wall, 1,
 * where the window's served reset ahead of `now` or the account's end set the horizon, else the 5-hour ceiling. The
 * trigger reads no weekly window, as the router's reads none. A window whose served utilization reaches 1 is spent and
 * fires nothing, since the router runs no round on a spent window, and a window with no utilization is not spent. On a
 * pool with the slow-down on, the 5-hour window reads the router's stretch test in its place: the `stretchProjection` of
 * the account's slow-down entry against the 5-hour ceiling, at the window's served horizon less the form's threshold.
 * The router serves an entry on a pool saved with the slow-down alone, so where
 * `savedSlowDown`, the saved pool's switch and false for a pool not saved yet, reads off, a member whose 5-hour
 * projection passes the 5-hour ceiling stands in `unsaved` where that instant lies ahead of `now`, unless its 5-hour
 * window is under the hold or spent. Each other account with no entry reads no 5-hour window, and neither does one
 * where that instant lies at or before `now`, whichever side of the entry's threshold the form's lies on, as the router
 * fires nothing there. Where the form's threshold equals the entry's, an entry with no figure reads no 5-hour window
 * either, and so does an entry whose figure stands at or under the 5-hour ceiling where the form's threshold lies above
 * the entry's, since the figure at that earlier instant reads no more than the stored one. Under each other value of
 * the form's threshold the served figure cannot tell the round, so the member stands in `unknown`, an entry with no
 * figure among them, unless its 5-hour window is under the hold or spent. The stretch round reads each pin's burn over
 * the entry's realized speed where it is above 0, as the router's demand does, and each other round the served burn.
 * The excess runs from the line to the horizon. A 5-hour window younger than twice the pool's burn average fires under
 * neither test, under any threshold of the form, as the router holds the round. With the slow-down on, such a member
 * stands in `held` only where the form's threshold equals the entry's, since its stretch figure stands at the entry's
 * instant. With no member over its line, the closest window is the one that projects the highest, a window under an
 * edited threshold left out.
 *
 * The round walks the pins the pool's pins route answers on the member, a pin the Sessions list hides among them, since
 * the router's round walks each pin under the pool's keys. A pin stands under a mark where its own mark names its
 * account, and it is warm before its first cold instant at `now`, by its served `warm` where it carries none. The
 * router's predicates leave a pin out by `leftOutAs`, and a priced pin that burns nothing on the window leaves under
 * `no_burn`, as does a pin served in dollars whose burn decays to 0 at `now`. The round orders the rest by their served
 * burn, decayed from the instant it was served to `now`: cold pins first, those whose move drops nothing by burn and
 * then those that drop thinking by
 * burn over the weighted drop, then warm ones by burn over the move's size, all by burn over the size under `always`,
 * and walks them by `shedMarks` toward the excess under `shedCap`. A move costs the pin's served move cost where the
 * pin is warm or the mode reads `always`, and a cold pin the share of the thinking its move drops. A member without
 * `eligible`, as one that the form adds carries none, counts as eligible where its account's routing is on and its
 * status carries no flag. Such a member in a cooldown still counts as eligible, since the row's cooldowns are scoped by
 * model and lane and the verdict's rule over them is the router's.
 *
 * The preview parts from the router's record in four places. A round whose walked pins that burn are each warm under
 * `never` reads `warm`, where the record reads `unpriced`. A target of zero or less reads no word, where the record
 * reads `standing` for a pin under a standing mark. A slowed member's burns divide by the entry's served speed, which
 * the router folds one step of its average further behind the read whose stretch figure it stores, so it stands one
 * step of the average away from the speed under the served figure. A window reads as spent by its served utilization,
 * where the router tests its own prediction. A pin whose move cost reads null prices at 0 in the pick, as the router's
 * pick prices it.
 */
export function shedPreview(
  pool: Pick<Pool, 'burnAverageSeconds' | 'fiveHourCeiling' | 'loadShedding' | 'shedCap' | 'slowDown' | 'slowDownStretchSeconds' | 'warmSessions' | 'weeklyCeiling' | 'windDownMinutes'> & {
    members: { accountId: string; eligible?: MemberEligibility; priority: number }[];
  },
  accounts: Account[],
  pins: PoolPin[],
  now: number,
  savedSlowDown: boolean,
): ShedPreview {
  const byId = new Map(accounts.map((a) => [a.id, a]));
  const listed = pool.members
    .flatMap((m) => {
      const account = byId.get(m.accountId);
      if (account === undefined) return [];
      // A member the form adds holds no stored verdict, so its account's own row stands in for the router's obstacles,
      // which leave a paused or a flagged account out ahead of each fit.
      const eligible = m.eligible === undefined ? account.routingEnabled && flagOf(account.status) === null : m.eligible === 'eligible';
      return [{ account, eligible, end: endOf(account, now), priority: m.priority }];
    })
    .sort((a, b) => a.priority - b.priority || a.account.label.localeCompare(b.account.label));
  // The preview's reading of the gate: a sibling has runway for a pin while its served projection sits under the
  // window's own ceiling on every window the pin's model draws. The router also adds the pin's rewrite and burn and
  // counts the round's planned reservations, which the served figures cannot replay, so this is an approximation of its
  // read. A sibling whose end falls inside the pool's wind-down is no destination whatever it reads, an end exactly the
  // wind-down away included. A sibling whose windows hold the 7-day window and no 5-hour one, as an approved Ultra
  // account's set does, is read on the 7-day window alone, since the router's fit books the windows of the
  // destination's set and nothing on a window that set lacks.
  const hasRunway = (source: string, model: string | null) =>
    listed.some(
      ({ account, eligible, end }) =>
        account.id !== source &&
        eligible &&
        !windingDown(pool, end, now) &&
        (isPaidSource(account)
          ? bucketRoom(account, now)
          : windowsOf(model)
              .filter((id) => id !== '5h' || windowOf(account, '5h') !== null || windowOf(account, '7d') === null)
              .every((id) => {
                const projection = windowOf(account, id)?.projection ?? null;
                return projection !== null && projection < ceilingOf(pool, id);
              })),
    );
  // `hasRunway` reads the model only through whether it draws the Fable week, so a member's pins share at most two
  // answers.
  const runwayMemo = new Map<string, boolean>();
  const runwayOf = (source: string, model: string | null): boolean => {
    const key = `${source}/${drawsFable(model)}`;
    const known = runwayMemo.get(key);
    if (known !== undefined) return known;
    const runway = hasRunway(source, model);
    runwayMemo.set(key, runway);
    return runway;
  };
  const windowMs = pool.burnAverageSeconds * 1_000;
  const thresholdMs = pool.slowDownStretchSeconds * 1_000;
  const hot: ShedHot[] = [];
  const held: ShedHeld[] = [];
  const unknown: string[] = [];
  const unsaved: string[] = [];
  // By id, since two accounts can share a label.
  const namedIds = new Set<string>();
  const nameMember = (account: Account): string => {
    namedIds.add(account.id);
    return account.label;
  };
  let reached = 0;
  let closest: ShedPreview['closest'] = null;
  let covered = 0;
  const byAccount = groupInto(
    pins.map((p): RoundPin => ({ ...p, standing: openMark(p) !== null, warm: p.warmUntil === null ? p.warm : pinTtlMs(p, now) !== null })),
    (p) => p.accountId,
  );
  /**
   * One round's walk on `account` over its pins on the window `fired` names, toward the target `targetOf` reads off the
   * walked burn. The served burn is a pin's share of the window its `burnWindow` names: the 5-hour window, or the 7-day
   * one on an account without it. A round on another window reads each pin's burn scaled by the account's burn on the
   * fired window over its burn on the pin's own, the preview's approximation of the router's pricing of each pin on the
   * fired window, and a pin served in dollars has no share to scale, so it reads unpriced, unless its dollars decay to
   * 0, where it leaves under `no_burn`. Each burn reads over the round's `speed`, which reads other than 1 in the
   * stretch round alone, whose excess the router reads off the unslowed demand.
   */
  const walkOn = (account: Account, onAccount: RoundPin[], fired: { burn: number | null; id: ShedWindow; speed: number }, targetOf: (total: number) => number) => {
    const burnOf = (p: RoundPin) => {
      const window = burnWindowOf(p.burnWindow);
      const own = window === null ? null : (windowOf(account, window)?.burn ?? null);
      const scale = fired.id === window ? 1 : own !== null && own > 0 && fired.burn !== null ? fired.burn / own : null;
      const served = p.burn === null || p.burnUnit !== 'window_share' ? null : burnDecayed(p.burn, p.burnAt, now, windowMs);
      return { burn: served === null || scale === null ? null : (served * scale) / fired.speed, served };
    };
    const left: (LeftOut | 'no_burn')[] = [];
    const walked = onAccount.flatMap((p, place) => {
      const word = leftOutAs(p, fired);
      if (word !== null) {
        left.push(word);
        return [];
      }
      const { burn, served } = burnOf(p);
      // A pin that burns nothing on the fired window has nothing to shed, so it leaves before the order and the guard's
      // sum, as the router's partition takes it. A pin served in dollars has no share to read, and it burns nothing
      // where its dollars decay to 0 at `now`.
      if (burn === 0 || (p.burnUnit === 'usd' && p.burn !== null && burnDecayed(p.burn, p.burnAt, now, windowMs) === 0)) {
        left.push('no_burn');
        return [];
      }
      return [
        {
          burn,
          dropCost: p.moveDropCost,
          dropSize: p.moveDropSize,
          // Its place among the account's pins, since two pins can join their ids to one text, as a slash in a session
          // or an agent id allows.
          id: place,
          moveCost: p.moveCost,
          order: served,
          runway: runwayOf(account.id, p.model),
          // A pin with no prompt size reported yet ranks as the cheapest rewrite, at one token, as the round reads it.
          size: p.moveSize ?? 1,
          standing: p.standing,
          warm: p.warm,
        },
      ];
    });
    type Pin = (typeof walked)[number];
    // A pin whose burn cannot be priced ranks after every priced pin of its group, as the router's round ranks it.
    const pricedFirst = (a: number | null, b: number | null) => compareFigures(a, b, 'desc');
    const perRewrite = (p: Pin) => (p.order === null ? null : p.order / p.size);
    const byRewrite = (a: Pin, b: Pin) => pricedFirst(perRewrite(a), perRewrite(b));
    // A cold pin's cache is rewritten wherever it runs next, so the pins whose move drops nothing lead by burn, and
    // those that drop thinking, which the session pays again as output, follow by burn over the weighted drop. A pin
    // with no priced burn ranks after every priced cold pin, those that drop thinking among them.
    const perDrop = (p: Pin) => (p.order === null ? null : p.dropSize === null ? p.order : p.order / p.dropSize);
    const coldOrder = (a: Pin, b: Pin) => (a.order === null || b.order === null ? 0 : Number(a.dropSize !== null) - Number(b.dropSize !== null)) || pricedFirst(perDrop(a), perDrop(b));
    const cold = walked.filter((p) => !p.warm).sort(coldOrder);
    const warm = walked.filter((p) => p.warm).sort(byRewrite);
    const ordered = pool.warmSessions === 'always' ? [...cold, ...warm].sort(byRewrite) : [...cold, ...warm];
    const total = walked.reduce((sum, p) => sum + (p.burn ?? 0), 0);
    // A cold pin's cache is rewritten wherever it runs next, so its move pays the dropped thinking's share alone. A
    // move the cost model sizes none of reads 0, as the router's pick reads it. Under `never` the walk stops after the
    // cold pins, so a warm pin stays in the order, where the guard still counts its burn, and is never marked.
    const walk = shedMarks(
      ordered.map((p) => ({ burn: p.burn, cost: pool.warmSessions === 'always' || p.warm ? (p.moveCost ?? 0) : (p.dropCost ?? 0), id: p.id, pastCold: pool.warmSessions === 'never' && p.warm, runway: p.runway, standing: p.standing })),
      targetOf(total),
    );
    const marks = new Set(walk.marks);
    return { label: account.label, left, quiet: walk.quiet, taken: walked.filter((p) => marks.has(p.id)), walked };
  };
  type Round = ReturnType<typeof walkOn>;
  /**
   * What the rounds mark, and why they mark nothing, read as one round, as `ShedPreview.quiet` states the rule. The
   * router runs a round per member, each with its own word, which the returned `rounds` reads by the same rule over
   * each round alone, one entry per member, where those words differ, so the line gives each member its own reason. The
   * word is null and the returned `rounds` empty where no round ran or one marked a session, and that list is empty
   * where the words agree.
   */
  const outcomeOf = (rounds: Round[]): { quiet: ShedCause | 'warm' | null; rounds: ShedPreview['rounds']; sessions: number; warm: number } => {
    const taken = rounds.flatMap((round) => round.taken);
    const warm = taken.filter((p) => p.warm).length;
    if (rounds.length === 0 || taken.length > 0) return { quiet: null, rounds: [], sessions: taken.length, warm };
    const quietOf = (group: Round[]): ShedCause | 'warm' => {
      const burns = group.flatMap((round) => round.walked.filter((p) => p.burn !== null));
      // The router reads a left-out pin's word only where its round walked no pin, and the fast lane names none.
      const leftOut = group.flatMap((round) => (round.walked.length === 0 ? round.left.flatMap((word) => (word === 'fast_lane' ? [] : [word])) : []));
      return firstCause(group.map((round) => round.quiet)) ?? (burns.length > 0 && burns.every((p) => pool.warmSessions === 'never' && p.warm) ? 'warm' : (firstCause(leftOut) ?? 'unpriced'));
    };
    const own = rounds.map((round) => ({ label: round.label, quiet: quietOf([round]) }));
    return { quiet: quietOf(rounds), rounds: new Set(own.map((r) => r.quiet)).size > 1 ? own : [], sessions: 0, warm: 0 };
  };
  // The router reads a window whose utilization reaches 1 as spent and runs no round there. A window with no
  // utilization is not spent.
  const spent = (w: RateLimitWindow): boolean => (w.utilization ?? 0) >= 1;
  const windowRounds: Round[] = [];
  for (const { account, end } of listed) {
    if (account.kind === 'api_key') continue;
    reached += 1;
    const onAccount = [...(byAccount.get(account.id) ?? [])]
      // The router walks an account's pins in key, session, agent and model order as bytes, which settles ties in the
      // sorts below.
      .sort((a, b) => byteOrder(a.keyId, b.keyId) || byteOrder(a.sessionId, b.sessionId) || byteOrder(a.agentId, b.agentId) || byteOrder(a.model, b.model));
    const five = windowOf(account, '5h');
    const entry = account.slowDown;
    const start = five === null ? null : windowStart(five, now);
    // A start at or after `now`, from a reset more than five hours ahead, is no reading of a fresh window, so it holds
    // nothing, as the router reads it.
    const heldNow = start !== null && start < now && now - start < 2 * windowMs;
    const stretchAhead = !heldNow && five !== null && five.horizon !== null && Date.parse(five.horizon) - thresholdMs > now;
    // Over a pool saved without the slow-down no account serves a stretch figure, so a 5-hour window over its ceiling
    // can fire a round behind the save that the served figures cannot tell, while one under the hold, one whose horizon
    // less the threshold has come and a spent one fire none.
    if (pool.slowDown && !savedSlowDown && stretchAhead && !spent(five) && five.projection !== null && five.projection > pool.fiveHourCeiling) {
      unsaved.push(nameMember(account));
      continue;
    }
    const thresholdEdited = pool.slowDown && entry !== null && thresholdMs !== entry.thresholdMs;
    // A raised threshold moves the stretch test to an earlier instant, where the router's figure, the utilization plus
    // burns that never fall, reads at most the stored one. So a stored figure at or under the 5-hour ceiling rules the
    // round out there.
    const ruledOut = thresholdEdited && thresholdMs > entry.thresholdMs && entry.stretchProjection !== null && entry.stretchProjection <= pool.fiveHourCeiling;
    // The form's threshold decides the stretch round where it equals the entry's. Under another threshold the router's
    // test fires nothing once the horizon less it has come, on either side of the entry's, nor under a raised one over
    // a stored figure that rules the round out, and a window under the hold or a spent one fires under neither. Each
    // other value needs a figure at another instant, which the route does not serve.
    if (thresholdEdited && !ruledOut && stretchAhead && !spent(five)) {
      unknown.push(nameMember(account));
      continue;
    }
    const readFive = (): WindowRead | null => {
      if (five === null || five.horizon === null || spent(five)) return null;
      const horizon = Date.parse(five.horizon);
      if (pool.slowDown) {
        // The route serves the figure the last selection stored, and the router's test reads none once the horizon less
        // the threshold has come. A form's threshold that differs from the entry's reaches this read once its instant
        // has come, for a member under the hold, or above the entry's over a figure that rules the round out, and
        // neither the trigger nor `held` takes the read there.
        if (entry === null || entry.stretchProjection === null || horizon - thresholdMs <= now) return null;
        // The router divides by the realized speed only where it is above 0, so a speed of 0 reads the served burn.
        return { burn: five.burn, horizon: horizon - thresholdMs, id: '5h', line: pool.fiveHourCeiling, projection: entry.stretchProjection, speed: entry.speed > 0 ? entry.speed : 1 };
      }
      if (five.projection === null) return null;
      return { burn: five.burn, horizon, id: '5h', line: lineOf(pool, five.resetsAt === null ? null : Date.parse(five.resetsAt), end, horizon, now), projection: five.projection, speed: 1 };
    };
    // One 5-hour read feeds the trigger and the hold's test, so a slowed member under the hold is named by its stretch
    // figure as well.
    const fiveRead = readFive();
    // Under an edited threshold the entry's figure stands at the stored instant, so it names neither a round nor the
    // closest window at the form's.
    const read = heldNow || thresholdEdited ? null : fiveRead;
    // A young 5-hour window under its line changes nothing in the round, so only one over it names its member: that
    // is the round the hold took away. Under an edited threshold the stretch figure stands at another instant, so it
    // names no round.
    if (heldNow && !thresholdEdited && fiveRead !== null && fiveRead.projection > fiveRead.line) {
      held.push({ ageMs: now - start, holdMs: 2 * windowMs, id: account.id, label: nameMember(account) });
    }
    if (read === null) continue;
    if (read.projection <= read.line) {
      if (closest === null || read.projection > closest.projection) closest = { horizon: read.horizon, label: account.label, projection: read.projection, window: read.id };
      continue;
    }
    // The router floors the time to the horizon at one second, so a horizon at or behind `now` keeps the excess finite.
    const excess = (read.projection - read.line) / (Math.max(read.horizon - now, 1_000) / HOUR);
    hot.push({ excess, horizon: read.horizon, id: account.id, label: account.label, projection: read.projection, window: read.id });
    if (!pool.loadShedding) continue;
    const round = walkOn(account, onAccount, { burn: read.burn, id: read.id, speed: read.speed }, (total) => Math.min(excess, pool.shedCap * total));
    covered += Math.min(round.taken.reduce((sum, p) => sum + (p.burn ?? 0), 0), excess);
    windowRounds.push(round);
  }
  const windows = outcomeOf(windowRounds);
  return {
    closest: hot.length === 0 ? closest : null,
    covered,
    held,
    hot,
    named: namedIds.size,
    off: !pool.loadShedding,
    quiet: windows.quiet,
    reached,
    rounds: windows.rounds,
    sessions: windows.sessions,
    unknown,
    unsaved,
    warm: windows.warm,
  };
}

/** The reason a round that marks no session reads for each word of `quiet`, `no_runway` keeping its own sentence. */
const QUIET_REASON: Record<Exclude<NonNullable<ShedPreview['quiet']>, 'no_runway'>, string> = {
  account_bound: 'each holds state on its account, which a move would lose.',
  ended: 'each agent has ended.',
  last_pin: 'each would leave its member too little burn.',
  no_burn: 'none burns.',
  off_window: 'none draws that window.',
  sliver: 'each is too small to move.',
  standing: 'the sessions already marked cover it.',
  unpriced: 'none is priced.',
  warm: 'each is warm.',
};

const STRETCH_UNKNOWN = (label: string): string =>
  `${label}'s stretch round under the edited threshold cannot be read from the served figures, so the preview marks nothing for it.`;

const SLOW_DOWN_UNSAVED = (label: string): string =>
  `${label}'s stretch round cannot be read until the pool is saved with its slow-down, so the preview marks nothing for it.`;

/** A kind of round's sentence: that no sibling has runway, why a round would mark no `noun`, or `marks` where its
 *  rounds mark a session. */
const roundLine = (quiet: ShedPreview['quiet'], noun: string, marks: string): string =>
  quiet === 'no_runway' ? 'No sibling has runway for them, so nothing would be marked.' : quiet !== null ? `A round there would mark no ${noun}: ${QUIET_REASON[quiet]}` : marks;

/** One member's sentence where the rounds' reasons differ: that no sibling has runway, or why its round would mark no
 *  `noun`. */
const memberLine = (r: RoundReason, noun: string): string =>
  r.quiet === 'no_runway' ? `No sibling has runway for ${r.label}'s ${noun}s, so nothing would be marked.` : `A round on ${r.label} would mark no ${noun}: ${QUIET_REASON[r.quiet]}`;

const reasonLines = ({ quiet, rounds }: Pick<ShedPreview, 'quiet' | 'rounds'>, noun: string, marks: string): string[] => (rounds.length > 0 ? rounds.map((r) => memberLine(r, noun)) : [roundLine(quiet, noun, marks)]);

/**
 * The shedding's dry run in up to three sentences, plus one per held, one per unknown and one per unsaved member, and a
 * sentence per member in place of the round's reason where its rounds would mark nothing for different reasons: the
 * switch when it is off, the members whose 5-hour projection crosses the ceiling or the one closest to it at its clock
 * time, and the round they would run, or that no sibling has runway for their sessions, or why a round would mark none
 * of them, then each member whose 5-hour round the hold keeps back, then each member whose stretch round the edited
 * threshold leaves unknown, then each member whose stretch round waits for the pool's save. With no member over the
 * ceiling, the sentence of the closest opens with `No other member` where a member stands in `held`, `unknown` or
 * `unsaved`, and it leaves where those lists name each member that the pass reached.
 */
export function shedPreviewLine(preview: ShedPreview, now: number = Date.now()): string {
  const off = preview.off ? ['5-hour shedding is off: no round runs.'] : [];
  const { closest, hot } = preview;
  const held = preview.held.map((h) => `${h.label}'s 5-hour window is ${minuteSpan(h.ageMs)} old, under the hold of ${minuteSpan(h.holdMs)}, so it runs no round yet.`);
  const unknown = preview.unknown.map(STRETCH_UNKNOWN);
  const unsaved = preview.unsaved.map(SLOW_DOWN_UNSAVED);
  if (hot.length === 0) {
    const nearest = closest === null ? '' : `: the closest is ${closest.label}, ${WINDOW_SHORT[closest.window]} ${percentText(closest.projection)} at ${instant(closest.horizon, now)}`;
    // A member that a later sentence holds back or cannot read may project over the ceiling, so the opening speaks of
    // the others alone, and of none where those sentences name each member that the pass reached.
    const first = preview.named === 0 ? 'No member' : preview.named < preview.reached ? 'No other member' : null;
    const opening = first === null ? [] : [`${first} projects over the ceiling${nearest}.`];
    return [...off, ...opening, ...held, ...unknown, ...unsaved].join(' ');
  }
  const over = `${plural(hot.length, 'member')} ${noun(hot.length, 'projects', 'project')} over the ceiling: ${hot.map((h) => h.label).join(', ')}.`;
  if (preview.off) return [...off, over, ...held, ...unknown, ...unsaved].join(' ');
  const count = plural(preview.sessions, 'session');
  return [over, ...reasonLines(preview, 'session', `A round there would mark ${count} (${preview.warm} warm), ${(preview.covered * 100).toFixed(1)} %/h of the excess, to move to a sibling with runway.`), ...held, ...unknown, ...unsaved].join(' ');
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
   * The members whose 7-day room, 1 less the 7-day reading, stands under their Fable line while the 7-day reading stands
   * under 1, in the members' order, whatever the pool's option, with the room and the Fable week left.
   */
  heldForFable: { fableLeft: number; label: string; room: number }[];
  migrate: boolean;
  protect: ProtectFableAllowance;
}

/**
 * The weekly group's dry run, replayed from the data the routes serve: each member's 7-day and Fable readings from the
 * accounts route, its `fableLine` from the pools route, and the weekly ceiling, Protect Fable allowance and Migrate when
 * spent as the dialog holds them. An API-key member and a usage-based seat stand at no line, as the router reads them,
 * and so does a member whose account did not load.
 */
export function weeklyPreview(
  pool: Pick<Pool, 'migrateWhenSpent' | 'protectFableAllowance' | 'weeklyCeiling'> & { members: { accountId: string; fableLine: number | null; priority: number }[] },
  accounts: Account[],
): WeeklyPreview {
  const byId = new Map(accounts.map((a) => [a.id, a]));
  const listed = pool.members
    .flatMap((m) => {
      const account = byId.get(m.accountId);
      return account === undefined || isPaidSource(account) ? [] : [{ account, fableLine: m.fableLine, priority: m.priority }];
    })
    .sort((a, b) => a.priority - b.priority || a.account.label.localeCompare(b.account.label));
  const lined = pool.weeklyCeiling < 1;
  const atCeiling: WeeklyPreview['atCeiling'] = [];
  const heldForFable: WeeklyPreview['heldForFable'] = [];
  let closest: WeeklyPreview['closest'] = null;
  for (const { account, fableLine } of listed) {
    const week = windowOf(account, '7d')?.utilization ?? null;
    const fable = windowOf(account, '7d_fable')?.utilization ?? null;
    const read = ([['7d', week], ['7d_fable', fable]] as const).flatMap(([window, used]) => (used === null ? [] : [{ used, window }]));
    if (lined) {
      const over = read.filter((w) => w.used >= pool.weeklyCeiling);
      if (over.length > 0) atCeiling.push({ label: account.label, windows: over });
      for (const w of read) if (w.used < pool.weeklyCeiling && (closest === null || w.used > closest.used)) closest = { label: account.label, ...w };
    }
    if (week !== null && week < 1 && fable !== null && fableLine !== null && 1 - week < fableLine) heldForFable.push({ fableLeft: 1 - fable, label: account.label, room: 1 - week });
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
