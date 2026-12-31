import { type Dispatch, type SetStateAction, useEffect, useRef, useState } from 'react';
import { clock } from '@/lib/clock';
import { type Followed, followPages, merged, type Overrun, type Paging, pagingFor, shownCount } from '@/lib/follow';
import { armPoll, counted, readQuiet, type Streak, streakFailed, streakLanded, useLatest } from '@/lib/hooks';

// One array for each render that has no list to draw, since a page's memos key on `rows`.
const NO_ROWS: never[] = [];

/**
 * The auto reload poll both logs run: every `intervalMs` while the polls do not rest (`pollsRest`), the page's `paused`
 * is false and the first page shows, read the newest pages up to now over the rows shown under `address` (the followed
 * rows it holds, else the list's), merge them under the fresh tint, keep an overrun's cursor with its poll's end, and
 * toast a failing streak once. When a wait ends a full interval after the last answer, the poll reads at once. A tick
 * or such a read that finds a poll of the hook still out is skipped, and so is one while no rows show under `address`
 * and the list's read has not failed, since the list's own read is then still out. The caller hands in the list's last
 * answer, its error and its paging state, and reads back the rows to draw, the error to show, the pager's next cursor
 * and the pager's Next handler, so nothing the caller passes depends on the hook's own state.
 *
 * A list whose read failed hands on no row and an empty count, since the rows it still holds can be another query's.
 * The followed rows and a poll's page that stands in for the list stay drawn while their address is in force.
 *
 * A list that answers `landedThrough` runs the poll under a watermark: every page of a poll reads the rows written
 * after it (`read`'s `landedAfter`), the list's own stamp first and then each poll's first page's, so a request that
 * finished below the rows shown lands among them. A list that answers none keeps the page walk from the newest page.
 */
export function useFollow<R>(input: {
  address: string;
  compare: (a: R, b: R) => number;
  cursor: string | undefined;
  error: string | null;
  /**
   * Whether the range holds its own end (a custom range), so a poll under a stale or a failed list notes a row it
   * withholds below the rows shown and keeps its stamp for the poll that lands it.
   */
  fixedEnd: boolean;
  identity: (row: R) => string;
  /** The auto reload interval in milliseconds, 0 for off. */
  intervalMs: number;
  list: { landedThrough?: number; nextCursor: string | null; rows: R[] } | null;
  next: (cursor: string, to?: number) => void;
  /** The page's own pause (an open drawer). A cursor page and the rest of the polls are the hook's. */
  paused: boolean;
  read: (cursor: string | undefined, to: number, landedAfter?: number) => Promise<{ landedThrough?: number; nextCursor: string | null; rows: R[] }>;
  stale: boolean;
}): { count: string; error: string | null; fresh: Set<string>; goNext: () => void; nextCursor: string | null; overrun: Overrun | null; rows: R[]; setFollowed: Dispatch<SetStateAction<Followed<R> | null>> } {
  const { address, compare, cursor, error, fixedEnd, identity, intervalMs, list, next, paused, read, stale } = input;
  const [followed, setFollowed] = useState<Followed<R> | null>(null);
  // The tint marks what the last poll brought, or after a rest what the read at its end and the tick after it brought,
  // and with auto reload off no poll follows to take it away.
  const [intervalSeen, setIntervalSeen] = useState(intervalMs);
  if (intervalSeen !== intervalMs) {
    setIntervalSeen(intervalMs);
    if (intervalMs === 0) setFollowed((f) => f && { ...f, fresh: new Set() });
  }
  // Dropped in the render that brings another address, so a filter changed away and back draws its new list rather than
  // the rows a poll brought before the change.
  if (followed !== null && followed.for !== address) setFollowed(null);
  // A cursor page draws the list's own rows, and the followed ones return with the first page.
  const following = followed !== null && followed.for === address && cursor === undefined ? followed : null;
  // A stand-in only holds the place of a list read that failed, so the list's answer under this query takes over with
  // its rows, its stamp and its cursor.
  if (following !== null && following.standIn !== null && error === null && list !== null && !stale) setFollowed(null);
  // The rows the poll merges into: those followed under this address, else the list's once it answers this query. While
  // the list still answers an earlier filter, its rows belong to that filter, so there is nothing to merge into yet.
  const shown = following?.rows ?? (stale ? null : (list?.rows ?? null));
  // The stamp the rows shown were read through, so it moves with them.
  const mark = following ? following.landedThrough : stale ? undefined : list?.landedThrough;
  const overrun = following?.overrun ?? null;
  const standIn = following?.standIn ?? null;
  // The poll outlives renders, so it reads the current address, rows and reader through a ref.
  const latest = useLatest({ address, compare, failed: error !== null, fixedEnd, identity, list: stale ? null : list, mark, overrun, read, shown, standIn });
  const streak = useRef<Streak>({ failing: false, paths: new Set() });
  // When the last poll answered, null until one has, so a wait that ends reads at once only after a full interval.
  const lastAnswered = useRef<number | null>(null);
  // The hook's polls still out. It outlives the poll's effect, so the read at once and the first tick after a drawer
  // closes, the interval changes or the first page returns skip while a poll from before it is out.
  const out = useRef(0);
  // The rows under the reader would move on an older page, so its cursor holds the poll until the first page returns.
  const polling = intervalMs > 0 && !paused && cursor === undefined;
  // A streak toasts once until the address or the interval changes, so the poll a pause's end arms runs on quiet.
  // Declared above the poll's effect, since an interval change re-runs that effect with a read at once, which has to
  // find the streak reset.
  useEffect(() => {
    streak.current.failing = false;
  }, [address, intervalMs]);
  useEffect(() => {
    if (!polling) return;
    // An answer that lands once the poll has stopped would tint rows no later poll clears.
    const armed = { alive: true };
    const failures = streak.current;
    // The rows the read at the end of a rest brought. The interval keeps its phase, so its next tick can follow that
    // read within milliseconds and bring nothing, and that tick's answer keeps their tint beside its own rows.
    let kept: { for: string; rows: Set<string> } | null = null;
    const poll = (returned = false) => {
      const { address: polled, compare: order, fixedEnd, identity: identify, list, mark: landedAfter, read: reader, shown: start, standIn: standing } = latest.current;
      // Every page of one poll reads from the same stamp and is handed the same instant, so a reader that bounds its
      // range by it walks one fixed range. A reader under a watermark may read to the router's clock instead, and the
      // instant still dates the poll's overrun and stand-in.
      const to = clock.now();
      const last = start?.[start.length - 1];
      const below = (r: R) => last !== undefined && order(r, last) > 0;
      // A stand-in is the list while it stands, so its page's cursor says whether the range holds rows past those
      // shown. A stale list hands none, since its cursor is another query's.
      const tail = standing === null ? list?.nextCursor : standing.cursor;
      // The list answered no next cursor, so every polled row is the list's whatever the range's end.
      const lands = tail === null;
      // On a custom range each page the poll reads notes a row it withholds below the rows shown while the ref holds no
      // list (a stale or a failed read) and no stand-in, since such a poll lands nothing below and the stamp must not
      // pass the row.
      let withheld = false;
      const page = (cursor: string | undefined) => {
        const answer = readQuiet(failures, () => reader(cursor, to, landedAfter));
        return answer.then((p) => {
          if (fixedEnd && list === null && standing === null && p.rows.some(below)) withheld = true;
          return p;
        });
      };
      // Before the list answers there is no row to stop at, so the poll reads the newest page alone and keeps the
      // cursor past it for the answer that stands in for a list read that failed.
      const pages: Promise<{ cursor?: string | null; landedThrough?: number; overrun: string | null; rows: R[] }> =
        start === null ? page(undefined).then((p) => ({ cursor: p.nextCursor, landedThrough: p.landedThrough, overrun: null, rows: p.rows })) : followPages(page, new Set(start.map(identify)), identify, below, landedAfter === undefined, () => armed.alive, lands);
      counted(out, pages).then(
        (polledPages) => {
          if (!armed.alive) return;
          lastAnswered.current = clock.now();
          streakLanded(failures);
          // An answer for filters the reader has left since lands nowhere.
          const current = latest.current;
          if (current.address !== polled) return;
          if (current.shown === null) {
            // A list read in flight after a failure keeps `failed` until it answers, so a poll that lands meanwhile
            // stands in for it untinted and clears its error, and the stand-in's rows stay drawn until the list answers
            // under the same address, a Refresh or another address.
            if (current.failed && polledPages.cursor !== undefined) setFollowed({ for: polled, fresh: new Set(), landedThrough: polledPages.landedThrough, overrun: null, rows: polledPages.rows, standIn: { cursor: polledPages.cursor, to } });
            return;
          }
          const known = new Set(current.shown.map(identify));
          // A gap an earlier poll left stays until a reload, and Next walks on from the newest one, which reaches the
          // older ones too.
          const next = polledPages.overrun === null ? current.overrun : { cursor: polledPages.overrun, to };
          const rows = merged(current.shown, polledPages.rows, identify, order);
          const brought = new Set(polledPages.rows.map(identify).filter((k) => !known.has(k)));
          const fresh = kept !== null && kept.for === polled ? new Set([...kept.rows, ...brought]) : brought;
          kept = returned ? { for: polled, rows: brought } : null;
          setFollowed({ for: polled, fresh, landedThrough: withheld ? landedAfter : (polledPages.landedThrough ?? landedAfter), overrun: next, rows, standIn: current.standIn });
        },
        (err: unknown) => {
          if (!armed.alive) return;
          // A failure under an address the reader has left since leaves the new address's streak to its own polls.
          streakFailed(failures, err, latest.current.address === polled);
        },
      );
    };
    // Only the read at the end of a rest keeps its tint through the tick after it.
    const disarm = armPoll(intervalMs, poll, () => out.current === 0 && (latest.current.shown !== null || latest.current.failed), () => lastAnswered.current);
    return () => {
      armed.alive = false;
      disarm();
    };
    // The poll reads the address, the rows and the reader through `latest`, so the effect re-arms only when the
    // interval or the pause changes.
  }, [intervalMs, latest, polling]);

  const failure = standIn === null ? error : null;
  const rows = following?.rows ?? (error === null ? list?.rows : null) ?? NO_ROWS;
  const fresh = following?.fresh ?? new Set<string>();
  // Past an overrun, Next walks on from the last row the poll read, so the rows it left are the next page. A poll that
  // stood in for the list walks on from its own page, under the end it read to.
  const walk = overrun ?? standIn;
  // The count line says whether more rows stand behind the drawn ones, which the stored cursor says while stale too.
  const shownCursor = walk === null ? (list?.nextCursor ?? null) : walk.cursor;
  const count = shownCount(rows, shownCursor, list !== null && failure === null);
  // A stale list's cursor is another query's, so Next waits for this query's own.
  const nextCursor = walk === null && stale ? null : shownCursor;
  const goNext = () => {
    if (!nextCursor) return;
    // The cursor pauses the poll, and the tint marks what the last poll brought with no poll to take it away.
    setFollowed((f) => f && { ...f, fresh: new Set() });
    next(nextCursor, walk?.to);
  };
  return { count, error: failure, fresh, goNext, nextCursor, overrun, rows, setFollowed };
}

/**
 * A log's paging under `address`. The cursor and the pages before it belong to the address they were read under, so a
 * change of the address (a filter, Reset, a link) drops them in the render that brings it, with no reset of their own
 * to render apart and read the old filters once more without the cursor. The stale entry is replaced in that same
 * render, so changing a filter back does not return to the page left behind under it. `pagedTo` is the end the walk's
 * cursor came from, and `reset` returns to the first page.
 */
export function usePaging(address: string): {
  /** Whether no page stands before this one, which is what the pager's First and Previous read. */
  atFirst: boolean;
  cursor: string | undefined;
  /** Walks on to `cursor` and keeps this page's cursor for the way back. `to` is the end the walk carries from
   * there, and a walk given no end keeps the one it holds. */
  next: (cursor: string, to?: number) => void;
  pagedTo: number | undefined;
  /** Back to the page before this one, under the end the walk holds. */
  previous: () => void;
  reset: () => void;
} {
  const [paging, setPaging] = useState<Paging>({ for: address, stack: [] });
  if (paging.for !== address) setPaging({ for: address, stack: [] });
  const { cursor, stack, to: pagedTo } = pagingFor(paging, address);
  return {
    atFirst: stack.length === 0,
    cursor,
    next: (nextCursor, to) => setPaging({ for: address, cursor: nextCursor, stack: [...stack, cursor], to: to ?? pagedTo }),
    pagedTo,
    previous: () => setPaging({ for: address, cursor: stack.at(-1), stack: stack.slice(0, -1), to: pagedTo }),
    reset: () => setPaging({ for: address, stack: [] }),
  };
}
