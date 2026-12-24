import assert from 'node:assert/strict';
import { after, afterEach, beforeEach, test } from 'node:test';
import { JSDOM } from 'jsdom';
import { stubBrowser } from '../smoke/browser.mjs';

// React reads whether a DOM exists when its module loads, so the window stands before the bundle is imported.
const { window } = new JSDOM('<!doctype html><html><body></body></html>', { pretendToBeVisual: true });
stubBrowser(window);
// The chart ink reads the theme on an animation frame, so the frame calls stand beside the DOM.
for (const key of ['document', 'navigator', 'HTMLElement', 'HTMLDialogElement', 'Element', 'Node', 'getComputedStyle', 'MouseEvent', 'Event', 'requestAnimationFrame', 'cancelAnimationFrame']) {
  Object.defineProperty(globalThis, key, { value: window[key], configurable: true, writable: true });
}
globalThis.window = window;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
// Node 26 carries a `localStorage` global of its own, which the bundle would read in place of the window's, so the
// getter hands it the window's storage.
Object.defineProperty(globalThis, 'localStorage', { configurable: true, get: () => window.localStorage });
after(() => window.close());
const { act, api, AppSettingsProvider, createElement: h, createMemoryRouter, createRoot, fakeClock, installClock, QuotaPage, RouterProvider, SessionProvider } = await import('./dist/ui.js');
const { MockApi } = await import('./dist/api.js');

// A subscription account that the page lists. No figure of it is read.
const account = (await new MockApi().listAccounts()).find((a) => a.kind === 'oauth' && !a.usageBased);
assert.ok(account, 'the mock holds a subscription account that is no usage-based seat');

const roots = [];
const reads = { getSession: api.getSession, listAccounts: api.listAccounts, refreshUsage: api.refreshUsage };
beforeEach(() => {
  // A frozen clock, so the page's poll and its ticking instant arm no window timer.
  const clock = fakeClock();
  clock.freeze(Date.UTC(2026, 9, 14, 12));
  installClock(clock);
  // The test build's api is the HTTP client, so the reads of the page and of the shell's session answer here.
  api.getSession = async () => ({ persistent: false, sessionId: 'session' });
  api.listAccounts = async () => [account];
});
afterEach(() => {
  for (const root of roots.splice(0)) act(() => root.unmount());
  document.body.replaceChildren();
  Object.assign(api, reads);
  installClock(null);
});

// A read answers on a promise, which settles after a synchronous act has returned, so the wait steps out of the act
// environment for a few scheduler turns.
async function settled() {
  globalThis.IS_REACT_ACT_ENVIRONMENT = false;
  for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setImmediate(resolve));
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
}

test('a second click on Refresh all while its read is out sends no second read', async () => {
  let refreshes = 0;
  api.refreshUsage = () => {
    refreshes += 1;
    return new Promise(() => {});
  };
  const router = createMemoryRouter([{ path: '/quota', element: h(QuotaPage) }], { initialEntries: ['/quota'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  act(() => root.render(h(SessionProvider, null, h(AppSettingsProvider, null, h(RouterProvider, { router })))));
  await settled();
  const pill = [...container.querySelectorAll('button')].find((b) => b.textContent?.trim() === 'Refresh all');
  act(() => pill?.click());
  assert.equal(refreshes, 1, "the first click reads the page's one account");
  act(() => pill?.click());
  assert.equal(refreshes, 1, 'the second click reads nothing');
});
