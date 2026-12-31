// Debugger sessions: which tabs the extension has attached to, and the one
// path through which every command to a tab goes.

import { errorText, fail } from './errors.js';

const PROTOCOL = '1.3';

// Tabs the debugger is attached to.
const attached = new Set();
// Why Chrome last took the debugger off a tab, until it is attached again.
const lastDetach = new Map();
// Tabs this extension is detaching itself; Chrome's detach event for them is not news.
const releasing = new Set();
// Work per tab runs one piece at a time, in the order it arrived.
const chains = new Map();
// Something large a tab's client fetches in several messages, until the tab is given back.
const large = new Map();
// Listeners for protocol events, per tab.
const listeners = new Map();

let onDetached = () => {};

// Called with (tabId, reason) when Chrome detaches the debugger by itself:
// the user pressed Cancel on the "debugging" bar, the tab closed, DevTools took over.
export function setDetachHandler(handler) {
  onDetached = handler;
}

export function enqueue(tabId, task) {
  const previous = chains.get(tabId) || Promise.resolve();
  const result = previous.then(task, task);
  const tail = result.catch(() => {});
  chains.set(tabId, tail);
  tail.then(() => {
    if (chains.get(tabId) === tail) chains.delete(tabId);
  });
  return result;
}

const RESTRICTED_SCHEME =
  /^(chrome|chrome-extension|chrome-untrusted|chrome-search|chrome-error|chrome-devtools|devtools|view-source|edge|brave|opera):/i;

// Why Chrome would not let an extension debug a page with this URL, if it would not.
export function restrictedReason(url) {
  if (RESTRICTED_SCHEME.test(url)) return 'Chrome does not let extensions debug its internal pages, other extensions\' pages or view-source pages';
  try {
    const { hostname, pathname } = new URL(url);
    if (hostname === 'chromewebstore.google.com' || (hostname === 'chrome.google.com' && pathname.startsWith('/webstore'))) {
      return 'Chrome does not let extensions debug the Chrome Web Store';
    }
  } catch {
    // Not a URL; Chrome decides.
  }
  return null;
}

export function isAttached(tabId) {
  return attached.has(tabId);
}

export function keep(tabId, value) {
  large.set(tabId, value);
}

export function kept(tabId) {
  return large.get(tabId);
}

function notAttached(tabId) {
  const reason = lastDetach.get(tabId);
  if (reason) {
    return fail('debugger_detached', `Chrome took the debugger off tab ${tabId} (${reason})`, { reason });
  }
  return fail('not_attached', `the debugger is not attached to tab ${tabId}`, { reason: '' });
}

// What a failed protocol command means.
function commandError(tabId, error, method) {
  const message = errorText(error);
  if (/Debugger is not attached|Detached while handling command|Target closed|Inspected target navigated or closed/i.test(message) || !attached.has(tabId)) {
    return notAttached(tabId);
  }
  if (/No node with given id|Could not find node with given id|Node with given id does not belong to the document|No node found for given backend id|Node is detached from document|Cannot find context with specified id|Document needs to be requested first|Node is not an Element|Could not find object/i.test(message)) {
    return fail('stale_node', message);
  }
  return fail('cdp_error', `${method}: ${message}`);
}

export async function send(tabId, method, params = {}) {
  if (!attached.has(tabId)) throw notAttached(tabId);
  try {
    return await chrome.debugger.sendCommand({ tabId }, method, params);
  } catch (error) {
    throw commandError(tabId, error, method);
  }
}

// Runs a page function on the DOM node behind `backend` (as `this`) and returns
// what it returns. The functions are fixed pieces of text kept in this extension.
export async function callOn(tabId, backend, functionDeclaration, args = []) {
  const { object } = await send(tabId, 'DOM.resolveNode', { backendNodeId: backend });
  try {
    const { result, exceptionDetails } = await send(tabId, 'Runtime.callFunctionOn', {
      objectId: object.objectId,
      functionDeclaration,
      arguments: args.map((value) => ({ value })),
      returnByValue: true,
    });
    if (exceptionDetails) {
      throw fail('cdp_error', (exceptionDetails.exception && exceptionDetails.exception.description) || exceptionDetails.text);
    }
    return result.value;
  } finally {
    if (object.objectId) await send(tabId, 'Runtime.releaseObject', { objectId: object.objectId }).catch(() => {});
  }
}

// Calls `listener(method, params)` for protocol events of the tab. Returns a function that stops it.
export function onEvent(tabId, listener) {
  if (!listeners.has(tabId)) listeners.set(tabId, new Set());
  listeners.get(tabId).add(listener);
  return () => {
    const set = listeners.get(tabId);
    if (set) {
      set.delete(listener);
      if (set.size === 0) listeners.delete(tabId);
    }
  };
}

export async function attach(tabId, page = true) {
  if (attached.has(tabId)) return;
  let tab;
  try {
    tab = await chrome.tabs.get(tabId);
  } catch {
    throw fail('no_such_tab', `there is no tab ${tabId}`);
  }
  const url = tab.url || tab.pendingUrl || '';
  const restricted = restrictedReason(url);
  if (restricted) throw fail('restricted_tab', `tab ${tabId} (${url}): ${restricted}`);

  try {
    await chrome.debugger.attach({ tabId }, PROTOCOL);
  } catch (error) {
    const message = errorText(error);
    if (/already attached/i.test(message)) {
      // A session of this extension that a restarted worker forgot can be let go and taken
      // again; one that belongs to DevTools or another extension cannot.
      try {
        await chrome.debugger.detach({ tabId });
        await chrome.debugger.attach({ tabId }, PROTOCOL);
      } catch {
        throw fail('debugger_busy', `another debugger is attached to tab ${tabId}: ${message}`);
      }
    } else if (/cannot access|cannot attach|not allowed/i.test(message)) {
      throw fail('restricted_tab', `tab ${tabId} (${url}): ${message}`);
    } else {
      throw fail('attach_failed', message);
    }
  }
  attached.add(tabId);
  lastDetach.delete(tabId);
  if (!page) return;
  try {
    await send(tabId, 'DOM.enable');
    await send(tabId, 'Accessibility.enable');
    // Pages in background tabs behave as if they had the focus, so input reaches them.
    await send(tabId, 'Emulation.setFocusEmulationEnabled', { enabled: true });
  } catch (error) {
    await release(tabId);
    throw error;
  }
}

// Takes the debugger off a tab. Harmless when it is not attached.
export async function release(tabId) {
  lastDetach.delete(tabId);
  listeners.delete(tabId);
  large.delete(tabId);
  if (!attached.has(tabId)) return;
  releasing.add(tabId);
  attached.delete(tabId);
  try {
    await chrome.debugger.detach({ tabId });
  } catch {
    // Chrome may have detached it already.
  } finally {
    releasing.delete(tabId);
  }
}

export async function releaseAll() {
  await Promise.all([...attached].map((tabId) => release(tabId)));
}

// A worker that was restarted does not know the sessions of its previous life.
export async function releaseStale() {
  try {
    const targets = await chrome.debugger.getTargets();
    await Promise.all(
      targets
        .filter((t) => t.attached && t.tabId !== undefined)
        .map((t) => chrome.debugger.detach({ tabId: t.tabId }).catch(() => {})),
    );
  } catch {
    // Nothing to clean.
  }
}

chrome.debugger.onDetach.addListener((source, reason) => {
  const tabId = source.tabId;
  if (tabId === undefined || releasing.has(tabId) || !attached.has(tabId)) return;
  attached.delete(tabId);
  listeners.delete(tabId);
  lastDetach.set(tabId, reason);
  onDetached(tabId, reason);
});

chrome.debugger.onEvent.addListener((source, method, params) => {
  const set = listeners.get(source.tabId);
  if (set) for (const listener of [...set]) listener(method, params);
});
