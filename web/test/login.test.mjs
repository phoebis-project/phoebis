import assert from 'node:assert/strict';
import { after, afterEach, test } from 'node:test';
import { JSDOM } from 'jsdom';

// React reads whether a DOM exists when its module loads, so the window stands before the bundle is imported.
const { window } = new JSDOM('<!doctype html><html><body></body></html>', { pretendToBeVisual: true });
for (const key of ['document', 'navigator', 'HTMLElement', 'HTMLDialogElement', 'Element', 'Node', 'getComputedStyle', 'MouseEvent', 'Event']) {
  Object.defineProperty(globalThis, key, { value: window[key], configurable: true, writable: true });
}
globalThis.window = window;
globalThis.IS_REACT_ACT_ENVIRONMENT = true;
after(() => window.close());
const { act, api, createElement: h, createRoot, LoginScreen } = await import('./dist/ui.js');

const roots = [];
const { login } = api;
afterEach(() => {
  for (const root of roots.splice(0)) act(() => root.unmount());
  document.body.replaceChildren();
  api.login = login;
});

// React tracks a field's value through the prototype's setter, so a case sets it there and fires a keystroke's event.
const setValue = Object.getOwnPropertyDescriptor(window.HTMLInputElement.prototype, 'value').set;

/** The login screen with `admin` typed into its secret field. */
function screen() {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  act(() => root.render(h(LoginScreen, { notice: null, onLoggedIn() {}, onRetry() {}, outage: null })));
  act(() => {
    const secret = container.querySelector('input[type="password"]');
    setValue.call(secret, 'admin');
    secret.dispatchEvent(new window.Event('input', { bubbles: true }));
  });
  return container;
}

test('a second click on Log in while the login is out sends no second login', () => {
  let logins = 0;
  api.login = () => {
    logins += 1;
    return new Promise(() => {});
  };
  const container = screen();
  const submit = container.querySelector('button[type="submit"]');
  act(() => submit?.click());
  assert.equal(logins, 1, 'the first click sends the login');
  act(() => submit?.click());
  assert.equal(logins, 1, 'the second click sends none');
});

test('a repeated Enter in the secret field submits nothing', () => {
  const secret = screen().querySelector('input[type="password"]');
  // jsdom submits no form on a key, so the case reads whether the default action that submits it in a browser stands.
  const submits = (repeat) => {
    let kept;
    act(() => {
      kept = secret.dispatchEvent(new window.KeyboardEvent('keydown', { bubbles: true, cancelable: true, key: 'Enter', repeat }));
    });
    return kept;
  };
  assert.deepEqual({ held: submits(true), pressed: submits(false) }, { held: false, pressed: true });
});
