import { IconChevronLeft, IconChevronRight, IconChevronsLeft } from './icons';
import { heldWhile } from './primitives';

/**
 * A log's First, Previous and Next page buttons, the first two off on the first page and Next off on the last. Each can
 * end there by its own press, so it keeps the focus while it is off. `atLast` holds while the read of a page is out
 * too, since the answer says whether a further page follows.
 */
export function PagerNav({ atFirst, atLast, onFirst, onNext, onPrevious }: { atFirst: boolean; atLast: boolean; onFirst: () => void; onNext: () => void; onPrevious: () => void }) {
  return (
    <div className="pager__nav">
      <button type="button" aria-label="First page" {...heldWhile(atFirst, onFirst)}>
        <IconChevronsLeft size={15} />
      </button>
      <button type="button" aria-label="Previous page" {...heldWhile(atFirst, onPrevious)}>
        <IconChevronLeft size={15} />
      </button>
      <button type="button" aria-label="Next page" {...heldWhile(atLast, onNext)}>
        <IconChevronRight size={15} />
      </button>
    </div>
  );
}
