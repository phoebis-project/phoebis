/** The width a line reads in the harness: every badge and chip measures 0 there, so each line holds all it may show. */
const LINE_PX = 1280;

/** Stands in what jsdom leaves out of a browser: the observer, the scroll calls and a line's width. */
export function stubBrowser(window) {
  class ResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  window.ResizeObserver = ResizeObserver;
  globalThis.ResizeObserver = ResizeObserver;
  window.Element.prototype.scrollIntoView = function () {};
  window.Element.prototype.scrollTo = function () {};
  Object.defineProperty(window.HTMLElement.prototype, 'clientWidth', {
    configurable: true,
    get() {
      return this.matches('.attention-line, .chip-line') ? LINE_PX : 0;
    },
  });
}
