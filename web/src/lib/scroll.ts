/** Brings an element to the top of the view, smoothly unless the reader asked for reduced motion. */
export function scrollToElement(el: Element | null | undefined): void {
  if (!el) return;
  const reduced = window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  el.scrollIntoView({ behavior: reduced ? 'auto' : 'smooth', block: 'start' });
}
