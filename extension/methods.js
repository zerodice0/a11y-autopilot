// The methods of the protocol: what the host may ask of the extension.

import { act } from './actions.js';
import { fail } from './errors.js';
import { attach, enqueue, release } from './session.js';
import { screenshot, screenshotPart } from './screenshot.js';
import { query, readNode, snapshot } from './tree.js';

function tabParam(params) {
  if (!Number.isInteger(params.tab)) throw fail('invalid_params', 'tab: expected an integer');
  return params.tab;
}

async function listTabs() {
  const tabs = await chrome.tabs.query({});
  return {
    tabs: tabs
      .filter((t) => t.id !== undefined && t.id >= 0)
      .map((t) => ({
        tab: t.id,
        window: t.windowId,
        title: t.title || '',
        url: t.url || t.pendingUrl || '',
        active: !!t.active,
        loading: t.status !== 'complete' || !!t.pendingUrl,
      })),
  };
}

// Opens a page in a new tab behind the one the user is looking at. The host decides by its
// URL whether a page may be opened, so only the exact URL that Chrome will use is taken; for
// another spelling of it the answer is that URL, for the host to look at again.
async function openTab(url) {
  let exact;
  try {
    exact = new URL(url).href;
  } catch {
    throw fail('invalid_url', `${JSON.stringify(url)} is not a URL`);
  }
  if (exact !== url) throw fail('not_canonical', `Chrome reads this URL as ${exact}`, { url: exact });
  const windows = await chrome.windows.getAll({ windowTypes: ['normal'] });
  // On macOS Chrome keeps running without a window.
  const tab = windows.length > 0 ? await chrome.tabs.create({ url, active: false }) : (await chrome.windows.create({ url, focused: false })).tabs[0];
  return { tab: tab.id };
}

// Work on one tab runs one piece at a time, in the order the host sent it.
function onTab(params, work) {
  const tabId = tabParam(params);
  return enqueue(tabId, () => work(tabId));
}

export async function handle(method, params) {
  switch (method) {
    case 'tabs':
      return listTabs();
    case 'open':
      return openTab(String(params.url));
    case 'attach':
      return onTab(params, async (tab) => {
        await attach(tab);
        return {};
      });
    case 'release':
      return onTab(params, async (tab) => {
        await release(tab);
        return {};
      });
    case 'snapshot':
      return onTab(params, (tab) => snapshot(tab, { maxNodes: params.maxNodes }));
    case 'read':
      return onTab(params, async (tab) => ({ node: await readNode(tab, params.backend) }));
    case 'query':
      return onTab(params, (tab) => query(tab, String(params.selector), params.limit));
    case 'screenshot':
      return onTab(params, (tab) => screenshot(tab, params));
    case 'screenshotPart':
      return onTab(params, (tab) => screenshotPart(tab, params.from));
    case 'act':
      return onTab(params, (tab) => act(tab, params));
    default:
      throw fail('unknown_method', `the extension has no method '${method}'`);
  }
}
