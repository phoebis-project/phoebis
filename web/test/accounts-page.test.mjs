import assert from 'node:assert/strict';
import { after, afterEach, beforeEach, test } from 'node:test';
import { JSDOM } from 'jsdom';

// React reads whether a DOM exists when its module loads, so the window stands before the bundle is imported.
const { window } = new JSDOM('<!doctype html><html><body></body></html>', { pretendToBeVisual: true });
// The chart ink reads the theme on an animation frame, so the frame calls stand beside the DOM.
for (const key of ['document', 'navigator', 'HTMLElement', 'HTMLDialogElement', 'Element', 'Node', 'getComputedStyle', 'MouseEvent', 'Event', 'requestAnimationFrame', 'cancelAnimationFrame']) {
  Object.defineProperty(globalThis, key, { value: window[key], configurable: true, writable: true });
}
globalThis.window = window;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
// Node 26 carries a `localStorage` global of its own, which the bundle would read in place of the window's, so the
// getter hands it the window's storage.
Object.defineProperty(globalThis, 'localStorage', { configurable: true, get: () => window.localStorage });
// jsdom has no showModal, so the shims keep the open attribute in step with the calls, as the smoke run's do.
window.HTMLDialogElement.prototype.showModal = function () {
  this.setAttribute('open', '');
};
window.HTMLDialogElement.prototype.close = function () {
  this.removeAttribute('open');
  this.dispatchEvent(new window.Event('close'));
};
after(() => window.close());
const { AccountsPage, act, api, ApiError, AppSettingsProvider, createElement: h, createMemoryRouter, createRoot, fakeClock, installClock, RouterProvider, SessionProvider, useToastQueue } = await import('./dist/ui.js');
const { MockApi } = await import('./dist/api.js');

// A subscription account that draws the allowance card, as the input shape the page lists. No figure of it is read.
const account = (await new MockApi().listAccounts()).find((a) => a.kind === 'oauth' && !a.usageBased);
assert.ok(account, 'the mock holds a subscription account that is no usage-based seat');

const roots = [];
const reads = { completePairing: api.completePairing, confirmPairing: api.confirmPairing, getAnalyticsReconciliations: api.getAnalyticsReconciliations, getAnalyticsUnusedAllowance: api.getAnalyticsUnusedAllowance, getQuotaHistory: api.getQuotaHistory, getSession: api.getSession, getSettings: api.getSettings, listAccounts: api.listAccounts, startPairing: api.startPairing };
beforeEach(() => {
  // A frozen clock, so the page's poll and its ticking instant arm no window timer.
  const clock = fakeClock();
  clock.freeze(Date.UTC(2026, 9, 14, 12));
  installClock(clock);
  // The test build's api is the HTTP client, so every read the page and the shell's session make answers here.
  api.getSession = async () => ({ persistent: false, sessionId: 'session' });
  api.listAccounts = async () => [account];
  api.getQuotaHistory = async () => [];
  api.getAnalyticsReconciliations = async () => ({ reconciliations: [], requestRetentionDays: 30 });
  // The route lists no reset for the account, so the card draws its sentence for that once the cost model stands.
  api.getAnalyticsUnusedAllowance = async () => ({ accounts: [] });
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

/** The Accounts view on `account`'s detail, under the providers the shell mounts it in, with `beside` next to it. */
async function mountDetail(beside = null) {
  const router = createMemoryRouter([{ path: '/accounts/:accountId', element: h(AccountsPage) }], { initialEntries: [`/accounts/${account.id}`] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  act(() => root.render(h(SessionProvider, null, beside, h(AppSettingsProvider, null, h(RouterProvider, { router })))));
  await settled();
  return container;
}

/** The session's toast queue at each render, which the shell would draw: the harness mounts no shell. */
function QueueProbe({ seen }) {
  seen.push(useToastQueue());
  return null;
}

const cardOf = (container, title) => [...container.querySelectorAll('.card')].find((c) => c.querySelector('.card__title')?.textContent?.trim() === title);
const allowanceCard = (container) => cardOf(container, 'Allowance left at reset');

test('a settings read that fails once, then Try again, draws the allowance card from the second answer', async () => {
  let settingsReads = 0;
  api.getSettings = async () => {
    settingsReads += 1;
    if (settingsReads === 1) throw new Error('the configuration store is unavailable');
    return { subscriptionCosts: { problem: null } };
  };
  const container = await mountDetail();
  const failed = allowanceCard(container);
  assert.deepEqual(
    [failed?.querySelector('.empty__title')?.textContent ?? null, failed?.querySelector('.empty__body')?.textContent ?? null],
    ['Could not load the weekly resets', 'the configuration store is unavailable'],
    'the failed settings read draws the card failed',
  );
  act(() => [...(failed?.querySelectorAll('button') ?? [])].find((b) => b.textContent?.trim() === 'Try again')?.click());
  await settled();
  const card = allowanceCard(container);
  assert.deepEqual(
    [card?.querySelector('.empty__title')?.textContent ?? null, card?.querySelector(':scope > p.muted')?.textContent ?? null],
    [null, "No weekly reset recorded yet. The first shows once this account's week ends."],
    "Try again reads the settings again, and the card draws from that answer's cost model",
  );
});

test('a quota history that fails draws its error, and no skeleton', async () => {
  api.getSettings = async () => ({ subscriptionCosts: { problem: null } });
  api.getQuotaHistory = async () => {
    throw new Error('the ledger is unavailable');
  };
  const card = cardOf(await mountDetail(), '7-day trend');
  assert.deepEqual(
    [card?.querySelector('.empty__title')?.textContent ?? null, card?.querySelector('.empty__body')?.textContent ?? null, card?.querySelectorAll('.skeleton').length],
    ['Could not load the 7-day trend', 'the ledger is unavailable', 0],
  );
});

test("a write of the detail's menu that the router refuses queues one failure with the router's words, naming no route", async () => {
  api.getSettings = async () => ({ subscriptionCosts: { problem: null } });
  api.listAccounts = async () => [{ ...account, status: 'funding_required' }];
  const seen = [];
  const container = await mountDetail(h(QueueProbe, { seen }));
  const { fetch: wire } = globalThis;
  globalThis.fetch = async () => new Response('{"error":"the account is not waiting on funding"}', { status: 409 });
  try {
    act(() => [...container.querySelectorAll('button')].find((b) => b.textContent?.trim() === 'Clear funding flag')?.click());
    act(() => [...(container.querySelector('dialog[open]')?.querySelectorAll('button') ?? [])].find((b) => b.textContent?.trim() === 'Clear')?.click());
    await settled();
  } finally {
    globalThis.fetch = wire;
  }
  assert.deepEqual(
    seen.at(-1).map((t) => [t.kind, t.message]),
    [['failure', 'the account is not waiting on funding']],
    "the refusal shows once, as a failure in the router's words, with no failure of the route ahead of it",
  );
});

test('an Enter held since Cancel of the label editor presses no Edit label', async () => {
  api.getSettings = async () => ({ subscriptionCosts: { problem: null } });
  const container = await mountDetail();
  const button = (label) => [...container.querySelectorAll('.detail__title button')].find((b) => (b.getAttribute('aria-label') ?? b.textContent?.trim()) === label);
  act(() => button('Edit label')?.click());
  act(() => button('Cancel')?.focus());
  act(() => button('Cancel')?.click());
  const edit = button('Edit label');
  assert.equal(edit !== undefined && document.activeElement === edit, true, 'the closed editor hands the focus to Edit label');
  // jsdom presses no button on a key, so the case reads whether the default action that presses it in a browser stands.
  const presses = (repeat) => {
    let kept;
    act(() => {
      kept = edit.dispatchEvent(new window.KeyboardEvent('keydown', { bubbles: true, cancelable: true, key: 'Enter', repeat }));
    });
    return kept;
  };
  assert.deepEqual({ held: presses(true), pressed: presses(false) }, { held: false, pressed: true });
});

test('a confirm that is out keeps its pairing, so its refusal lands there', async () => {
  api.getSettings = async () => ({ subscriptionCosts: { problem: null } });
  api.listAccounts = async () => [{ ...account, label: 'studio' }];
  api.startPairing = async () => ({ authorizeUrl: 'https://claude.ai/oauth', expiresAt: '2026-10-14T12:10:00Z', id: 'pairing', redirectUri: 'http://localhost:1/callback', state: 'state' });
  api.completePairing = async () => ({ email: 'studio@example.com', organization: 'Studio', state: 'state' });
  let refuse;
  api.confirmPairing = () => new Promise((_, reject) => (refuse = reject));
  const container = await mountDetail();
  const dialog = () => container.querySelector('dialog[open]');
  const press = (root, label) => act(() => [...(root?.querySelectorAll('button') ?? [])].find((b) => b.textContent?.trim() === label)?.click());
  press(container, 'Re-pair');
  await settled();
  const callback = dialog()?.querySelector('input');
  act(() => {
    Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set.call(callback, 'code');
    callback.dispatchEvent(new window.Event('input', { bubbles: true }));
  });
  press(dialog(), 'Submit');
  await settled();
  press(dialog(), 'Confirm');
  assert.ok(refuse, 'the confirm is out');
  act(() => dialog()?.querySelector('.dialog__close')?.click());
  press(dialog(), 'Cancel');
  refuse(new ApiError(409, 'studio holds a credential sealed under another storage key', 'sealed_under_another_key'));
  await settled();
  assert.deepEqual(
    [dialog()?.querySelector('.dialog__title')?.textContent ?? null, dialog()?.querySelector('[role="alert"]')?.textContent ?? null],
    ['Re-pair studio', 'studio holds a credential sealed under another storage key'],
  );
  assert.ok([...(dialog()?.querySelectorAll('button') ?? [])].some((b) => b.textContent?.trim() === 'Disconnect'), 'Disconnect stands in the same dialog');
});
