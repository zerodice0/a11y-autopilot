// What `act` does to a node of a tab: click, fill, type, key, select, setFiles, activate.
//
// Everything is addressed by the backend id of a DOM node. Before an action the node
// is read again and compared with the identity the host remembers (`identity`): a
// node that has changed role or name since it was read is not the one that was meant.

import { fail } from './errors.js';
import { isPrintable, parseKey, pressKey } from './keys.js';
import { callOn, onEvent, send } from './session.js';
import { describe, readNode } from './tree.js';

// How long a click may take to open a file chooser.
const CHOOSER_WAIT = 10_000;

// Page functions. Each is a fixed piece of text that runs on one element (`this`) and
// returns a small result; none of them takes code from a caller.

// Focuses a field and selects its content so that what is inserted replaces it.
const FILL_PREPARE = `function () {
  const el = this;
  if (el.disabled) return { error: 'disabled' };
  if (el.readOnly) return { error: 'readonly' };
  const tag = el.tagName;
  const type = (el.type || '').toLowerCase();
  const typedAsValue = ['date', 'time', 'datetime-local', 'month', 'week', 'color', 'range'];
  if (tag === 'INPUT' && typedAsValue.includes(type)) return { kind: 'value' };
  if (tag === 'INPUT' || tag === 'TEXTAREA') {
    el.focus();
    try { el.select(); } catch (e) {}
    return { kind: 'text' };
  }
  if (el.isContentEditable) {
    el.focus();
    const range = document.createRange();
    range.selectNodeContents(el);
    const selection = getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    return { kind: 'editable' };
  }
  return { error: 'unsupported', tag };
}`;

// Sets the value the way the page's own scripts would see a person set it.
const SET_VALUE = `function (value) {
  const descriptor = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(this), 'value');
  if (descriptor && descriptor.set) descriptor.set.call(this, value); else this.value = value;
  this.dispatchEvent(new Event('input', { bubbles: true }));
  this.dispatchEvent(new Event('change', { bubbles: true }));
}`;

const FIRE_CHANGE = `function () { this.dispatchEvent(new Event('change', { bubbles: true })); }`;

// Focuses a field and puts the caret at the end of its content.
const TYPE_PREPARE = `function () {
  const el = this;
  if (el.disabled) return { error: 'disabled' };
  if (el.readOnly) return { error: 'readonly' };
  const tag = el.tagName;
  if (tag === 'INPUT' || tag === 'TEXTAREA') {
    el.focus();
    try { const end = el.value.length; el.setSelectionRange(end, end); } catch (e) {}
    return { kind: 'text' };
  }
  if (el.isContentEditable) {
    el.focus();
    const range = document.createRange();
    range.selectNodeContents(el);
    range.collapse(false);
    const selection = getSelection();
    selection.removeAllRanges();
    selection.addRange(range);
    return { kind: 'editable' };
  }
  return { error: 'unsupported', tag };
}`;

const FOCUS = `function () { if (this.focus) this.focus(); }`;

// Chooses an option of a <select> by index, label or value.
const SELECT_OPTION = `function (choice) {
  if (this.tagName !== 'SELECT') return { error: 'unsupported', tag: this.tagName };
  const options = Array.from(this.options);
  const labelOf = (o) => (o.label || o.text || '').trim();
  let found = -1;
  if (choice.index !== undefined) found = choice.index < options.length ? choice.index : -1;
  else if (choice.label !== undefined) found = options.findIndex((o) => labelOf(o) === choice.label.trim());
  else {
    found = options.findIndex((o) => o.value === choice.value);
    if (found < 0) found = options.findIndex((o) => labelOf(o) === choice.value.trim());
  }
  if (found < 0) return { error: 'option_not_found', options: options.slice(0, 30).map(labelOf) };
  if (options[found].disabled) return { error: 'option_disabled', option: labelOf(options[found]) };
  this.selectedIndex = found;
  this.dispatchEvent(new Event('input', { bubbles: true }));
  this.dispatchEvent(new Event('change', { bubbles: true }));
  return { selected: labelOf(options[found]) };
}`;

// Whether a node that was hit at a point is the target, inside it, around it, or its label.
const RELATED = `function (other) {
  if (!other) return false;
  if (this === other || this.contains(other) || other.contains(this)) return true;
  const label = other.closest && other.closest('label');
  return !!label && label.control === this;
}`;

const FOCUSED_IS_PASSWORD = `(() => {
  const el = document.activeElement;
  return !!el && el.tagName === 'INPUT' && (el.type || '').toLowerCase() === 'password';
})()`;

// Reads the node again and checks it is the one the caller meant.
export async function verified(tabId, params) {
  const node = await readNode(tabId, params.backend);
  if (params.identity) {
    const { role, name } = params.identity;
    if (node.role !== role || (node.name ?? null) !== (name ?? null)) {
      throw fail('stale_ref', `the element is now ${node.role} ${JSON.stringify(node.name ?? null)}`, {
        role: node.role,
        name: node.name ?? null,
      });
    }
  }
  return node;
}

// The part of the page that is on screen: its size and where it starts on the page.
async function visibleViewport(tabId) {
  try {
    const metrics = await send(tabId, 'Page.getLayoutMetrics');
    const viewport = metrics.cssVisualViewport || metrics.visualViewport;
    return { width: viewport.clientWidth, height: viewport.clientHeight, pageX: viewport.pageX || 0, pageY: viewport.pageY || 0 };
  } catch {
    return null;
  }
}

// The corners of the node's boxes in the window, after scrolling it into view.
export async function quadsOf(tabId, backend) {
  await send(tabId, 'DOM.scrollIntoViewIfNeeded', { backendNodeId: backend }).catch(() => {});
  try {
    return (await send(tabId, 'DOM.getContentQuads', { backendNodeId: backend })).quads;
  } catch {
    return []; // An element without a box has no quads.
  }
}

// A point inside the visible part of the node's box.
async function clickPoint(tabId, backend) {
  const quads = await quadsOf(tabId, backend);
  const viewport = await visibleViewport(tabId);
  for (const quad of quads) {
    const xs = [quad[0], quad[2], quad[4], quad[6]];
    const ys = [quad[1], quad[3], quad[5], quad[7]];
    let left = Math.min(...xs);
    let right = Math.max(...xs);
    let top = Math.min(...ys);
    let bottom = Math.max(...ys);
    if (viewport) {
      left = Math.max(left, 0);
      top = Math.max(top, 0);
      right = Math.min(right, viewport.width);
      bottom = Math.min(bottom, viewport.height);
    }
    if (right - left >= 1 && bottom - top >= 1) {
      return { x: (left + right) / 2, y: (top + bottom) / 2, scrollX: viewport ? viewport.pageX : 0, scrollY: viewport ? viewport.pageY : 0 };
    }
  }
  throw fail('not_visible', 'the element has no visible area to click');
}

// Fails when something else is on top of the point that is about to be clicked.
async function checkNotCovered(tabId, backend, point) {
  let hit;
  try {
    // Unlike mouse events, this lookup counts from the top left of the page, not of the screen.
    hit = await send(tabId, 'DOM.getNodeForLocation', {
      x: Math.round(point.x + point.scrollX),
      y: Math.round(point.y + point.scrollY),
      includeUserAgentShadowDOM: false,
      ignorePointerEventsNone: true,
    });
  } catch {
    return; // The lookup is a safeguard; without it the click goes ahead.
  }
  if (!hit || !hit.backendNodeId || hit.backendNodeId === backend) return;
  const [target, other] = await Promise.all([
    send(tabId, 'DOM.resolveNode', { backendNodeId: backend }),
    send(tabId, 'DOM.resolveNode', { backendNodeId: hit.backendNodeId }),
  ]);
  try {
    const { result } = await send(tabId, 'Runtime.callFunctionOn', {
      objectId: target.object.objectId,
      functionDeclaration: RELATED,
      arguments: [{ objectId: other.object.objectId }],
      returnByValue: true,
    });
    if (result.value !== true) {
      const covering = await describe(tabId, hit.backendNodeId).catch(() => null);
      throw fail('obscured', `another element covers the click point${covering ? ` (a ${covering.name.toLowerCase()})` : ''}`);
    }
  } finally {
    for (const { object } of [target, other]) {
      if (object.objectId) await send(tabId, 'Runtime.releaseObject', { objectId: object.objectId }).catch(() => {});
    }
  }
}

async function click(tabId, backend) {
  const point = await clickPoint(tabId, backend);
  await checkNotCovered(tabId, backend, point);
  const at = { x: point.x, y: point.y, button: 'left', clickCount: 1 };
  await send(tabId, 'Input.dispatchMouseEvent', { type: 'mouseMoved', x: point.x, y: point.y });
  await send(tabId, 'Input.dispatchMouseEvent', { ...at, type: 'mousePressed', buttons: 1 });
  await send(tabId, 'Input.dispatchMouseEvent', { ...at, type: 'mouseReleased', buttons: 0 });
}

function refusal(prepared, what) {
  if (prepared.error === 'disabled') return fail('disabled', 'the element is disabled');
  if (prepared.error === 'readonly') return fail('action_unsupported', 'the field is read-only');
  return fail('action_unsupported', `${what} needs a text field, a textarea or an editable element, not a ${String(prepared.tag || 'node').toLowerCase()}`);
}

function refuseSecure(node, what) {
  if (node.secure) throw fail('secure_field', `${what} is refused: the element is a password field`);
}

async function fill(tabId, params, node) {
  refuseSecure(node, 'fill');
  const text = String(params.value);
  const prepared = await callOn(tabId, params.backend, FILL_PREPARE);
  if (prepared.error) throw refusal(prepared, 'fill');
  if (prepared.kind === 'value' || (prepared.kind === 'text' && text === '')) {
    await callOn(tabId, params.backend, SET_VALUE, [text]);
    return;
  }
  if (prepared.kind === 'editable' && text === '') {
    await pressKey(tabId, 'Backspace');
    return;
  }
  await send(tabId, 'Input.insertText', { text });
  // A field fires `change` when it loses focus; the plan expects the value to be committed.
  await callOn(tabId, params.backend, FIRE_CHANGE);
}

async function typeText(tabId, params, node) {
  refuseSecure(node, 'type');
  const prepared = await callOn(tabId, params.backend, TYPE_PREPARE);
  if (prepared.error) throw refusal(prepared, 'type');
  await send(tabId, 'Input.insertText', { text: String(params.text) });
}

async function typeIntoFocus(tabId, params) {
  const { result } = await send(tabId, 'Runtime.evaluate', { expression: FOCUSED_IS_PASSWORD, returnByValue: true });
  if (result.value === true) throw fail('secure_field', 'type is refused: the focused element is a password field');
  await send(tabId, 'Input.insertText', { text: String(params.text) });
}

async function key(tabId, params, node) {
  const parsed = parseKey(params.key);
  if (node) {
    await callOn(tabId, params.backend, FOCUS);
    if (node.secure && isPrintable(parsed)) throw fail('secure_field', 'typing is refused: the element is a password field');
  } else if (isPrintable(parsed)) {
    const { result } = await send(tabId, 'Runtime.evaluate', { expression: FOCUSED_IS_PASSWORD, returnByValue: true });
    if (result.value === true) throw fail('secure_field', 'typing is refused: the focused element is a password field');
  }
  await pressKey(tabId, params.key);
}

async function selectOption(tabId, params) {
  const choice =
    params.index !== undefined ? { index: params.index } : params.label !== undefined ? { label: params.label } : { value: String(params.value) };
  const outcome = await callOn(tabId, params.backend, SELECT_OPTION, [choice]);
  if (outcome.error === 'option_not_found') {
    throw fail('option_not_found', `no option matches; the options are ${outcome.options.map((o) => JSON.stringify(o)).join(', ')}`);
  }
  if (outcome.error === 'option_disabled') throw fail('action_unsupported', `the option ${JSON.stringify(outcome.option)} is disabled`);
  if (outcome.error) throw fail('action_unsupported', `select needs a <select> element, not a ${outcome.tag.toLowerCase()}`);
}

async function setFiles(tabId, params) {
  const files = params.files;
  if (!Array.isArray(files) || files.length === 0) throw fail('invalid_params', 'files: expected a non-empty array of paths');
  const described = await describe(tabId, params.backend);
  if (described.name === 'INPUT' && (described.attrs.type || '').toLowerCase() === 'file') {
    await send(tabId, 'DOM.setFileInputFiles', { files, backendNodeId: params.backend });
    return;
  }
  // A button that opens a file chooser: catch the chooser instead of letting it open.
  await send(tabId, 'Page.enable');
  await send(tabId, 'Page.setInterceptFileChooserDialog', { enabled: true });
  let timer;
  let stop = () => {};
  try {
    const opened = new Promise((resolve, reject) => {
      timer = setTimeout(
        () => reject(fail('chooser_timeout', `clicking the element did not open a file chooser within ${CHOOSER_WAIT / 1000} s`)),
        CHOOSER_WAIT,
      );
      stop = onEvent(tabId, (method, eventParams) => {
        if (method === 'Page.fileChooserOpened') resolve(eventParams);
      });
    });
    opened.catch(() => {});
    await click(tabId, params.backend);
    const chooser = await opened;
    if (chooser.mode === 'selectSingle' && files.length > 1) {
      throw fail('action_unsupported', 'the file chooser takes one file, not several');
    }
    await send(tabId, 'DOM.setFileInputFiles', { files, backendNodeId: chooser.backendNodeId });
  } finally {
    clearTimeout(timer);
    stop();
    await send(tabId, 'Page.setInterceptFileChooserDialog', { enabled: false }).catch(() => {});
  }
}

async function activate(tabId) {
  let tab;
  try {
    tab = await chrome.tabs.update(tabId, { active: true });
  } catch {
    throw fail('no_such_tab', `there is no tab ${tabId}`);
  }
  await chrome.windows.update(tab.windowId, { focused: true });
}

export async function act(tabId, params) {
  const op = params.op;
  if (op === 'activate') {
    await activate(tabId);
    return {};
  }
  const targeted = params.backend !== undefined;
  if (!targeted && op !== 'type' && op !== 'key') throw fail('invalid_params', `${op} needs a target`);
  if (!targeted) {
    if (op === 'type') await typeIntoFocus(tabId, params);
    else await key(tabId, params, null);
    return {};
  }
  const node = await verified(tabId, params);
  if (node.disabled) throw fail('disabled', 'the element is disabled');
  switch (op) {
    case 'click':
      await click(tabId, params.backend);
      break;
    case 'fill':
      await fill(tabId, params, node);
      break;
    case 'type':
      await typeText(tabId, params, node);
      break;
    case 'key':
      await key(tabId, params, node);
      break;
    case 'select':
      await selectOption(tabId, params);
      break;
    case 'setFiles':
      await setFiles(tabId, params);
      break;
    default:
      throw fail('invalid_params', `unknown op '${op}'`);
  }
  return {};
}

