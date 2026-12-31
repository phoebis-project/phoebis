import assert from 'node:assert/strict';
import { after, afterEach, beforeEach, test } from 'node:test';
import { JSDOM } from 'jsdom';
import { stubBrowser } from '../smoke/browser.mjs';

// React reads whether a DOM exists when its module loads, so the window stands before the bundle is imported.
const { window } = new JSDOM('<!doctype html><html><body></body></html>', { pretendToBeVisual: true });
stubBrowser(window);
for (const key of ['document', 'navigator', 'HTMLElement', 'HTMLDialogElement', 'Element', 'Node', 'getComputedStyle', 'MouseEvent', 'Event']) {
  Object.defineProperty(globalThis, key, { value: window[key], configurable: true, writable: true });
}
globalThis.window = window;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
// Node 26 carries a `localStorage` global of its own, which the bundle would read in place of the window's, so the
// getter hands it the window's storage.
Object.defineProperty(globalThis, 'localStorage', { configurable: true, get: () => window.localStorage });
after(() => window.close());
const { act, api, AppSettingsProvider, createElement: h, createMemoryRouter, createRoot, fakeClock, installClock, RequestsPage, RouterProvider, RoutingLogPage, SessionProvider } = await import('./dist/ui.js');
const { MockApi } = await import('./dist/api.js');

const mock = new MockApi();
const settings = await mock.getSettings();
// One decision as the input shape the log lists, with the members that a case reads set by `decided`.
const decision = (await mock.listRoutingLog({ limit: 100 })).rows.find((r) => r.type === 'decision');
assert.ok(decision, 'the mock lists a decision');
/** A decision of the session `session`, taken at `at`. */
const decided = (session, at) => ({ ...decision, at, requestId: `req_${session}`, sessionId: session });
const FIRST = decided('session-first', '2026-10-14T11:57:00.000Z');
const SECOND = decided('session-second', '2026-10-14T11:58:00.000Z');
const THIRD = decided('session-third', '2026-10-14T11:59:00.000Z');
const logPage = (rows) => ({ counts: null, nextCursor: null, rows });

const CALL = { accountId: 'primary', durationMs: 40, errorCode: null, feature: 'artifacts', id: 'req_call', keyId: 'laptop', method: 'GET', outcome: 'forwarded', path: '/v1/files', receivedAt: '2026-10-14T11:58:00.000Z', status: 200 };

const roots = [];
const standing = { ...api };
let clock;
beforeEach(() => {
  // A frozen clock, so a page's poll and its ticking instant run on a case's tick alone.
  clock = fakeClock();
  clock.freeze(Date.UTC(2026, 9, 14, 12));
  installClock(clock);
  // The test build's api is the HTTP client, so every read the pages and the shell's session make answers here.
  api.getSession = async () => ({ persistent: false, sessionId: 'session' });
  api.getSettings = async () => settings;
  for (const read of ['listAccounts', 'listCatalog', 'listGuardrails', 'listKeys', 'listPools']) api[read] = async () => [];
  api.listRequests = async () => ({ nextCursor: null, requests: [] });
});
afterEach(() => {
  for (const root of roots.splice(0)) act(() => root.unmount());
  document.body.replaceChildren();
  Object.assign(api, standing);
  installClock(null);
});

// A read answers on a promise, which settles after a synchronous act has returned, so the wait steps out of the act
// environment for a few scheduler turns.
async function settled() {
  globalThis.IS_REACT_ACT_ENVIRONMENT = false;
  for (let i = 0; i < 5; i += 1) await new Promise((resolve) => setImmediate(resolve));
  globalThis.IS_REACT_ACT_ENVIRONMENT = true;
}

/** The log at `path`, under the providers the shell mounts it in. */
async function mount(path) {
  const routes = [
    { path: '/requests', element: h(RequestsPage) },
    { path: '/requests/:requestId', element: h(RequestsPage) },
    { path: '/routing-log', element: h(RoutingLogPage) },
  ];
  const router = createMemoryRouter(routes, { initialEntries: [path] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  act(() => root.render(h(SessionProvider, null, h(AppSettingsProvider, null, h(RouterProvider, { router })))));
  await settled();
  return {
    errorTitle: () => container.querySelector('.empty--error .empty__title')?.textContent ?? null,
    press: async (label) => {
      act(() => container.querySelector(`button[aria-label="${label}"]`).click());
      await settled();
    },
    read: (selector) => [...container.querySelectorAll(selector)].map((el) => el.title),
    to: async (next) => {
      act(() => void router.navigate(next));
      await settled();
    },
  };
}
const SESSIONS = '.routing-log__session a';

test('a filter change whose read fails draws the error and no row of the filter before', async () => {
  api.listRoutingLog = async (query) => {
    if (query.accountIds.length > 0) throw new Error('ledger locked');
    return logPage([FIRST]);
  };
  const page = await mount('/routing-log');
  assert.deepEqual(page.read(SESSIONS), ['session-first']);
  await page.to('/routing-log?accounts=primary');
  assert.deepEqual([page.errorTitle(), page.read(SESSIONS)], ['Could not load the routing log', []]);
});

test('a list behind a filter change ends at the change', async () => {
  const ends = [];
  api.listRoutingLog = async (query) => {
    ends.push(query.to);
    return logPage([]);
  };
  const page = await mount('/routing-log');
  act(() => clock.tick(600_000));
  await page.to('/routing-log?accounts=primary');
  assert.deepEqual(ends, ['2026-10-14T12:00:00.000Z', '2026-10-14T12:10:00.000Z']);
});

test('a filter changed away and back draws its new list', async () => {
  // The first list, the poll over it, the other account's list and the first account's new one, in the order read.
  const answers = [[FIRST], [SECOND, FIRST], [], [THIRD, SECOND, FIRST]];
  api.listRoutingLog = async () => logPage(answers.shift());
  const page = await mount('/routing-log?accounts=primary');
  await page.press('Auto reload interval');
  act(() => [...document.querySelectorAll('.popover [role="menuitemradio"]')].find((b) => b.textContent === '5 s').click());
  act(() => clock.tick(5_000));
  await settled();
  assert.deepEqual(page.read(SESSIONS), ['session-second', 'session-first'], 'the poll brought the second row');
  await page.to('/routing-log?accounts=secondary');
  await page.to('/routing-log?accounts=primary');
  assert.deepEqual(page.read(SESSIONS), ['session-third', 'session-second', 'session-first']);
});

test('an Enter held since Close details leaves the request details closed', async () => {
  const { requests } = await mock.listRequests({ limit: 1 });
  api.listRequests = async () => ({ nextCursor: null, requests });
  api.getRequest = (id) => mock.getRequest(id);
  const page = await mount(`/requests/${requests[0].id}`);
  act(() => document.querySelector('button[aria-label="Close details"]').focus());
  await page.press('Close details');
  const row = document.querySelector('.requests__table tbody tr');
  assert.equal(document.activeElement === row, true, 'the close hands the focus to the row');
  const opens = async (repeat) => {
    act(() => row.dispatchEvent(new window.KeyboardEvent('keydown', { bubbles: true, cancelable: true, key: 'Enter', repeat })));
    await settled();
    return document.querySelector('.drawer') !== null;
  };
  assert.deepEqual([await opens(true), await opens(false)], [false, true], 'a repeat opens nothing, and a press opens the details');
});

test('a feature call read that fails over held rows draws the error row', async () => {
  let reads = 0;
  api.listFeatureCalls = async () => {
    reads += 1;
    if (reads > 1) throw new Error('ledger locked');
    return { featureCalls: [CALL], nextCursor: null };
  };
  const calls = '.requests__time .sub';
  const page = await mount('/requests#feature-calls');
  assert.deepEqual(page.read(calls), ['req_call']);
  // A preset's window moves with the clock, and Refresh reads the calls again under the moved one.
  act(() => clock.tick(1_000));
  await page.press('Refresh');
  assert.deepEqual([page.errorTitle(), page.read(calls)], ['Could not load the feature calls', []]);
});
