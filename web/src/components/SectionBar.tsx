import { Tabs } from '@/components/ui/primitives';

const tabId = (section: string): string => `tab-${section}`;
/** The attributes of the panel that the bar's tab for `section` controls. */
export const sectionPanel = (section: string): { 'aria-labelledby': string; id: string; role: 'tabpanel' } =>
  ({ 'aria-labelledby': tabId(section), id: section, role: 'tabpanel' });

/**
 * A page's sticky section bar, shared by the Analytics, Quota and Requests pages: the `.section-bar` around `Tabs`
 * labeled "Sections", one tab per section and the shown one selected. The stylesheet docks the bar under the shell's
 * sticky block through its `--main-top` token, and under a sticky filter bar whose height the page sets as
 * `--filters-height`.
 */
export function SectionBar<T extends string>({ onChoose, sections, shown }: { onChoose: (id: T) => void; sections: readonly { id: T; label: string }[]; shown: T }): JSX.Element {
  return (
    <div className="section-bar">
      <Tabs<T> label="Sections" value={shown} onChange={onChoose} tabs={sections.map((s) => ({ controls: s.id === shown ? s.id : undefined, id: tabId(s.id), label: s.label, value: s.id }))} />
    </div>
  );
}
