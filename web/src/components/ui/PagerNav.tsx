import { IconChevronLeft, IconChevronRight, IconChevronsLeft } from './icons';
import { heldWhile } from './primitives';

/**
 * A log's First, Previous and Next page buttons, the first two off on the first page and Next off on the last. A press
 * of Next starts the read of its page, and `waiting` holds while that read is out. Next waits for its answer where
 * `atLast` holds as well, since the answer says whether a further page follows.
 */
export function PagerNav({ atFirst, atLast, onFirst, onNext, onPrevious, waiting }: { atFirst: boolean; atLast: boolean; onFirst: () => void; onNext: () => void; onPrevious: () => void; waiting: boolean }) {
  return (
    <div className="pager__nav">
      <button type="button" onClick={onFirst} disabled={atFirst} aria-label="First page">
        <IconChevronsLeft size={15} />
      </button>
      <button type="button" onClick={onPrevious} disabled={atFirst} aria-label="Previous page">
        <IconChevronLeft size={15} />
      </button>
      <button type="button" disabled={atLast && !waiting} aria-label="Next page" {...heldWhile(atLast && waiting, onNext)}>
        <IconChevronRight size={15} />
      </button>
    </div>
  );
}
