// The methods of the protocol: what the host may ask of the extension.

import { act } from './actions.js';
import { fail } from './errors.js';
import { attach, enqueue, release } from './session.js';
import { closeTab, listTabs, navigateTab, openTab } from './tabs.js';
import { screenshot, screenshotPart } from './screenshot.js';
import { query, readNode, snapshot } from './tree.js';

function tabParam(params) {
  if (!Number.isInteger(params.tab)) throw fail('invalid_params', 'tab: expected an integer');
  return params.tab;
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
    case 'navigate':
      return onTab(params, (tab) => navigateTab(tab, String(params.url), params.timeoutMs));
    case 'close':
      return onTab(params, (tab) => closeTab(tab));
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
