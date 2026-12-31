// Only tabs created here may be navigated by address or closed.

import { fail } from './errors.js';
import { attach, isAttached, onEvent, release, send } from './session.js';

const ownKey = (tab) => `ownTab:${tab}`;
const owned = chrome.storage.session;

// Separate keys let independent tabs be recorded and removed concurrently.
chrome.tabs.onRemoved.addListener((tab) => {
  void owned.remove(ownKey(tab));
});

export async function listTabs() {
  const tabs = await chrome.tabs.query({});
  const keys = await owned.get(null);
  return {
    ownership: true,
    tabs: tabs
      .filter((t) => t.id !== undefined && t.id >= 0)
      .map((t) => ({
        tab: t.id,
        window: t.windowId,
        title: t.title || '',
        url: t.url || t.pendingUrl || '',
        active: !!t.active,
        loading: t.status !== 'complete' || !!t.pendingUrl,
        own: keys[ownKey(t.id)] === true,
      })),
  };
}

async function requireOwn(tab) {
  const key = ownKey(tab);
  if ((await owned.get(key))[key] !== true) {
    throw fail('not_own_tab', `tab ${tab} was not opened by this extension; nothing was done`);
  }
}

// The host checks the URL Chrome will actually use, not just the spelling it was given.
function canonical(url) {
  let exact;
  try {
    exact = new URL(url).href;
  } catch {
    throw fail('invalid_url', `${JSON.stringify(url)} is not a URL`);
  }
  if (exact !== url) throw fail('not_canonical', `Chrome reads this URL as ${exact}`, { url: exact });
}

export async function openTab(url) {
  canonical(url);
  const windows = await chrome.windows.getAll({ windowTypes: ['normal'] });
  // On macOS Chrome keeps running without a window.
  const tab = windows.length > 0 ? await chrome.tabs.create({ url, active: false }) : (await chrome.windows.create({ url, focused: false })).tabs[0];
  await owned.set({ [ownKey(tab.id)]: true });
  return { tab: tab.id };
}

const unsaved = (tab) => fail('unsaved_changes', `tab ${tab} asks to stay on its page; the page was left open`);

// Ask without starting a real unload, which can bring a background tab to the front.
// Chrome only prompts after sticky user activation. Do not grant it just to check.
const CHECK_UNLOAD = `(() => {
  function asksToStay(frame) {
    let doc;
    try { doc = frame.document; } catch { return false; }
    for (let i = 0; i < frame.length; i++) {
      if (asksToStay(frame.frames[i])) return true;
    }
    if (!frame.navigator.userActivation.hasBeenActive) return false;
    const event = doc.createEvent('BeforeUnloadEvent');
    event.initEvent('beforeunload', false, true);
    frame.dispatchEvent(event);
    return event.defaultPrevented || event.returnValue !== '';
  }
  return asksToStay(window);
})()`;

// A trusted-only handler, another origin, or a change after the check can still prompt.
// Listen before sending the request, and cancel rather than discarding its changes.
async function leaving(tab, operation, timeoutMs, work, checkUnload = true) {
  const attached = isAttached(tab);
  let off;
  let timer;
  let enabled = false;
  let expired = false;
  let dismissing;
  try {
    await attach(tab, false);
    const dialog = new Promise((_, reject) => {
      off = onEvent(tab, (method, event) => {
        if (method === 'Page.javascriptDialogOpening' && event.type === 'beforeunload' && !dismissing) {
          dismissing = send(tab, 'Page.handleJavaScriptDialog', { accept: false });
          dismissing.then(() => reject(unsaved(tab)), reject);
        }
      });
    });
    const leave = async () => {
      await send(tab, 'Page.enable');
      enabled = true;
      if (checkUnload) {
        const check = await send(tab, 'Runtime.evaluate', { expression: CHECK_UNLOAD, returnByValue: true });
        if (check.exceptionDetails) throw fail('unload_check_failed', 'could not check whether the page can be left safely');
        if (check.result.value) throw unsaved(tab);
      }
      if (!expired) return work();
    };
    const timeout = new Promise((_, reject) => {
      timer = setTimeout(() => {
        expired = true;
        reject(fail(`${operation}_timeout`, `Chrome did not confirm ${operation} of tab ${tab}`));
      }, timeoutMs);
    });
    let result;
    try {
      result = await Promise.race([leave(), dialog, timeout]);
    } catch (error) {
      if (!dismissing) throw error;
    }
    // Page.navigate reports ERR_ABORTED before dismissal has finished.
    if (dismissing) {
      await dismissing;
      throw unsaved(tab);
    }
    return result;
  } finally {
    clearTimeout(timer);
    off?.();
    if (enabled && isAttached(tab)) await send(tab, 'Page.disable').catch(() => {});
    if (!attached) await release(tab);
  }
}

export async function navigateTab(tab, url, timeoutMs = 15_000) {
  await requireOwn(tab);
  canonical(url);
  const current = await chrome.tabs.get(tab);
  const hashOnly = !current.pendingUrl && url.includes('#') && current.url !== url
    && current.url?.split('#', 1)[0] === url.split('#', 1)[0];
  // Page.navigate replies at commit (including a same-document commit), not when the
  // request is queued. The host can now wait on the new page's tabs status.
  const result = await leaving(tab, 'navigation', timeoutMs, () => send(tab, 'Page.navigate', { url }), !hashOnly);
  if (result.isDownload || result.errorText) {
    throw fail('navigation_failed', result.errorText || 'the address started a download rather than opening a page');
  }
  return {};
}

export async function closeTab(tab) {
  await requireOwn(tab);
  await leaving(tab, 'close', 10_000, () => chrome.tabs.remove(tab));
  return {};
}
