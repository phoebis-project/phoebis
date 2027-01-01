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
// jsdom has no showModal, so the shims keep the open attribute in step with the calls, as the smoke run's do.
window.HTMLDialogElement.prototype.showModal = function () {
  this.setAttribute('open', '');
};
window.HTMLDialogElement.prototype.close = function () {
  this.removeAttribute('open');
  this.dispatchEvent(new window.Event('close'));
};
after(() => window.close());
const { act, createElement: h, createRoot, Dialog, Field, Input, Toast, Warning } = await import('./dist/ui.js');

const roots = [];
afterEach(() => {
  for (const root of roots.splice(0)) act(() => root.unmount());
  document.body.replaceChildren();
});

/**
 * An open dialog whose onClose counts its calls, with `unsaved` as a form page passes it. Its footer holds a Save
 * button, a second control after the X, so a case can tell the control that held the focus from the first one.
 */
function dialog(unsaved) {
  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  roots.push(root);
  const closes = { count: 0 };
  act(() =>
    root.render(
      h(
        Dialog,
        {
          footer: h('button', { type: 'button' }, 'Save'),
          onClose: () => {
            closes.count += 1;
          },
          open: true,
          title: 'Edit',
          unsaved,
        },
        'body',
      ),
    ),
  );
  const element = container.querySelector('dialog');
  return { close: element.querySelector('.dialog__close'), closes, element, save: buttonIn(element, 'Save') };
}

/** The discard question, an open dialog of its own, or null while none is asked. */
const question = () => [...document.querySelectorAll('dialog[open]')].find((d) => d.textContent.includes('Discard changes?')) ?? null;
const buttonIn = (el, label) => [...el.querySelectorAll('button')].find((b) => b.textContent.trim() === label);
// A node compared through assert.equal is serialized whole on a mismatch, which never finishes on a jsdom tree, so
// the focus is asserted by identity with a short name of the element in the message.
const describe = (el) => (el ? `${el.tagName.toLowerCase()}${el.className ? `.${String(el.className).split(' ').join('.')}` : ''}` : 'none');
const focusedIs = (el, what) => assert.ok(document.activeElement === el, `${what}, not ${describe(document.activeElement)}`);
/** A click whose target is the dialog element itself, which is where a click on the backdrop lands. */
const clickOn = (el) => act(() => el.dispatchEvent(new window.MouseEvent('click', { bubbles: true })));
/** The cancel event the Escape key raises; answers whether a listener prevented it. */
const cancel = (el, cancelable) => {
  let prevented = false;
  act(() => {
    prevented = !el.dispatchEvent(new window.Event('cancel', { cancelable }));
  });
  return prevented;
};

test('an unchanged dialog closes on a click on its own element', () => {
  const { closes, element } = dialog(false);
  clickOn(element);
  assert.equal(closes.count, 1);
  assert.ok(question() === null, 'no question opens');
});

test('an unsaved dialog asks on the outside click and keeps editing', () => {
  const { close, closes, element, save } = dialog(true);
  act(() => save.focus());
  clickOn(element);
  const q = question();
  assert.ok(q, 'a second open dialog carries the question');
  assert.match(q.textContent, /This dialog has changes that are not saved\./);
  assert.equal(document.activeElement.textContent.trim(), 'Keep editing', 'the question opens with Keep editing focused');
  assert.equal(closes.count, 0);
  act(() => buttonIn(q, 'Keep editing').click());
  assert.ok(question() === null, 'Keep editing closes the question alone');
  assert.equal(closes.count, 0);
  assert.equal(element.hasAttribute('open'), true);
  focusedIs(save, 'the focus is back on the control that held it');
  assert.ok(document.activeElement !== close, 'the first control did not take it');
});

test('Keep editing hands the focus back to the last control the dialog held when the click took it away', () => {
  // A click on the backdrop moves the focus off the control before the dialog hears the click, as a mouse does.
  const { closes, element, save } = dialog(true);
  act(() => save.focus());
  act(() => save.blur());
  focusedIs(document.body, 'the focus left the dialog before the click');
  clickOn(element);
  assert.ok(question(), 'the dialog asks');
  act(() => buttonIn(question(), 'Keep editing').click());
  assert.equal(closes.count, 0);
  focusedIs(save, 'the last control the dialog held has the focus again');
});

test('a focusin on the dialog element itself is ignored, so Keep editing returns to the last control before it', () => {
  // The dialog element is no control to hand the focus back to: recorded, it would send Keep editing to the X.
  const { closes, element, save } = dialog(true);
  act(() => save.focus());
  act(() => save.blur());
  act(() => element.dispatchEvent(new window.Event('focusin', { bubbles: true })));
  clickOn(element);
  assert.ok(question(), 'the dialog asks');
  act(() => buttonIn(question(), 'Keep editing').click());
  assert.equal(closes.count, 0);
  focusedIs(save, 'the control the dialog held before its own focusin has the focus again');
});

test('a dialog that mounts open records the focus showModal gives it', () => {
  // A browser's showModal moves the focus into the dialog before any later effect runs, and the control it lands on
  // need not be the first one, so the shim focuses Save (the X comes first) as it opens.
  const shim = window.HTMLDialogElement.prototype.showModal;
  window.HTMLDialogElement.prototype.showModal = function () {
    this.setAttribute('open', '');
    buttonIn(this, 'Save')?.focus();
  };
  try {
    const { close, closes, element, save } = dialog(true);
    focusedIs(save, 'showModal focused Save');
    const outside = document.createElement('button');
    document.body.append(outside);
    act(() => outside.focus());
    clickOn(element);
    assert.ok(question(), 'the dialog asks');
    act(() => buttonIn(question(), 'Keep editing').click());
    assert.equal(closes.count, 0);
    focusedIs(save, 'the control showModal focused has the focus again');
    assert.ok(document.activeElement !== close, 'the first control did not take it');
  } finally {
    window.HTMLDialogElement.prototype.showModal = shim;
  }
});

test('Keep editing focuses the first control of the dialog when none held the focus', () => {
  const { close, element } = dialog(true);
  focusedIs(document.body, 'nothing holds the focus before the click');
  clickOn(element);
  act(() => buttonIn(question(), 'Keep editing').click());
  focusedIs(close, 'the first control a Tab reaches has the focus');
});

test('a closed dialog holds no body in the document, its reopening draws the body, and Keep editing hands the focus back', () => {
  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  roots.push(root);
  const render = (open) => act(() => root.render(h(Dialog, { footer: h('button', { type: 'button' }, 'Save'), onClose: () => {}, open, title: 'Edit', unsaved: true }, h('input', { 'aria-label': 'Name' }))));
  const name = () => container.querySelector('input[aria-label="Name"]');
  render(false);
  const element = container.querySelector('dialog');
  assert.ok(element, 'the closed dialog keeps its element');
  assert.ok(name() === null, 'the closed dialog holds no body control');
  render(true);
  assert.ok(container.querySelector('dialog') === element, 'the element that opens is the one that stayed mounted');
  assert.ok(name(), 'the open dialog draws its body');
  act(() => name().focus());
  clickOn(element);
  assert.ok(question(), 'the dialog asks');
  act(() => buttonIn(question(), 'Keep editing').click());
  focusedIs(name(), 'the body control that held the focus has it again');
});

test('Discard closes the dialog', () => {
  const { closes, element } = dialog(true);
  clickOn(element);
  act(() => buttonIn(question(), 'Discard').click());
  assert.equal(closes.count, 1);
  assert.ok(question() === null, 'the question is closed');
});

test('the cancel event asks on an unsaved dialog and closes an unchanged one', () => {
  const unsaved = dialog(true);
  assert.equal(cancel(unsaved.element, true), true, 'the cancel is prevented, so the element stays open under the question');
  assert.ok(question(), 'the unsaved dialog asks');
  assert.equal(unsaved.closes.count, 0);
  act(() => buttonIn(question(), 'Keep editing').click());
  const unchanged = dialog(false);
  cancel(unchanged.element, true);
  assert.equal(unchanged.closes.count, 1, 'the unchanged dialog closes');
  assert.ok(question() === null, 'the question stays closed');
});

test('an uncancelable cancel closes an unsaved dialog without asking', () => {
  const { closes, element } = dialog(true);
  cancel(element, false);
  assert.equal(closes.count, 1);
  assert.ok(question() === null, 'no question opens');
});

/**
 * An open dialog that the browser closes by force, as Chromium does on a second Escape with no activation between: an
 * uncancelable cancel, then the element's own close. Its owner turns `open` false on that cancel where `closes` holds.
 */
function forcedClose(closes) {
  const container = document.createElement('div');
  document.body.append(container);
  const root = createRoot(container);
  roots.push(root);
  const render = (open) =>
    root.render(
      h(
        Dialog,
        {
          onClose: () => {
            if (closes) render(false);
          },
          open,
          title: 'Edit',
        },
        'body',
      ),
    );
  act(() => render(true));
  const element = container.querySelector('dialog');
  cancel(element, false);
  act(() => element.close());
  return element;
}

test('a dialog the browser closed shows again while its owner keeps it open, and stays closed once its owner closed it', () => {
  assert.equal(forcedClose(false).hasAttribute('open'), true, 'the owner that keeps it open has it back');
  assert.equal(forcedClose(true).hasAttribute('open'), false, 'the owner that closed it keeps it closed');
});

test('a dialog whose write is out takes no way out, and closes once the answer landed', () => {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  const closes = { count: 0 };
  const onClose = () => {
    closes.count += 1;
  };
  const render = (busy) => act(() => root.render(h(Dialog, { busy, onClose, open: true, title: 'Edit', unsaved: true }, 'body')));
  render(true);
  const element = container.querySelector('dialog');
  const close = element.querySelector('.dialog__close');
  act(() => close.click());
  assert.equal(closes.count, 0, 'the X closes nothing');
  cancel(element, true);
  assert.equal(closes.count, 0, 'an Escape closes nothing');
  cancel(element, false);
  act(() => element.close());
  assert.equal(closes.count, 0, 'an Escape that the browser carries out itself leaves the owner alone');
  assert.equal(element.hasAttribute('open'), true, 'and the element shows again');
  clickOn(element);
  assert.equal(closes.count, 0, 'a click beside the dialog closes nothing');
  assert.ok(question() === null, 'no way out asks to discard what is being written');
  render(false);
  act(() => close.click());
  assert.equal(closes.count, 1, 'the X closes the dialog behind the answer');
});

test('an Escape on the question keeps editing', () => {
  const { closes, element } = dialog(true);
  clickOn(element);
  cancel(question(), true);
  assert.ok(question() === null, 'the question closed alone');
  assert.equal(closes.count, 0);
  assert.equal(element.hasAttribute('open'), true);
});

test('a warning turned on fills the status region that stood empty before it', () => {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  act(() => root.render(h(Warning, { when: false }, 'Bodies are captured.')));
  const region = container.querySelector('[role="status"]');
  assert.ok(region !== null);
  assert.equal(region.textContent, '');
  act(() => root.render(h(Warning, { when: true }, 'Bodies are captured.')));
  assert.ok(container.querySelector('[role="status"]') === region, 'the region is the node of the first render');
  assert.equal(region.textContent, 'Bodies are captured.');
});

test("the toast's region stands before its first toast and holds its text behind it", () => {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  const render = (queue, open) =>
    act(() => root.render(h('div', { className: 'shell' }, h(Dialog, { onClose: () => {}, open, title: 'Edit' }, 'body'), h(Toast, { onDone: () => {}, queue }))));
  const inShell = () => container.querySelector('.shell > [role="status"]');
  render([], false);
  const region = inShell();
  assert.ok(region !== null, 'the region stands with no toast queued');
  assert.equal(region.textContent, '');
  render([{ id: 1, kind: 'confirmation', message: 'Label saved', path: null }], false);
  assert.ok(inShell() === region, 'the first toast enters the node of the first render');
  assert.equal(region.textContent, 'Label saved');
  render([], true);
  // A save closes its dialog and queues its message in one handler, so both arrive in one render.
  render([{ id: 2, kind: 'confirmation', message: 'Pool saved', path: null }], false);
  assert.ok(inShell() === region, "the shell's region stood through the dialog");
  assert.equal(region.textContent, 'Pool saved');
});

test("a field's control is described by its hint", () => {
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  roots.push(root);
  act(() => root.render(h('div', null, h(Field, { hint: 'Short name used in pools and logs.', label: 'Label' }, h(Input)), h(Field, { label: 'Notes' }, h(Input)))));
  const [hinted, plain] = container.querySelectorAll('input');
  assert.equal(document.getElementById(hinted.getAttribute('aria-describedby') ?? '')?.textContent, 'Short name used in pools and logs.');
  assert.equal(plain.hasAttribute('aria-describedby'), false, 'a field with no hint names none');
});
