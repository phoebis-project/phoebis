import { useId } from 'react';
import { IconColumns } from './icons';
import { Popover, useOpener } from './Popover';
import { Button } from './primitives';

/**
 * A 32 px secondary button with IconColumns at 14 and the count of shown columns as its text, the title "Columns:
 * {shown} of {all} shown" and the aria-label "Columns", its checkbox grid in a Popover. The popover is portalled, so
 * the container needs nothing of its own.
 */
export function ColumnsControl<C extends string>({ columns, onChange, visible }: { columns: readonly { id: C; label: string }[]; onChange: (next: Set<C>) => void; visible: ReadonlySet<C> }): JSX.Element {
  const opener = useOpener();
  const headId = useId();
  return (
    <>
      <Button {...opener.button} size="sm" icon={<IconColumns size={14} />} aria-label="Columns" aria-haspopup="dialog" title={`Columns: ${visible.size} of ${columns.length} shown`}>
        {visible.size}
      </Button>
      <Popover {...opener.box} labelledBy={headId}>
        <span className="sr-only" id={headId}>
          Columns
        </span>
        <div className="cols-popover">
          {columns.map((c) => (
            <label key={c.id}>
              <input
                type="checkbox"
                checked={visible.has(c.id)}
                onChange={(e) => {
                  const next = new Set(visible);
                  if (e.target.checked) next.add(c.id);
                  else next.delete(c.id);
                  onChange(next);
                }}
              />
              {c.label}
            </label>
          ))}
        </div>
      </Popover>
    </>
  );
}
