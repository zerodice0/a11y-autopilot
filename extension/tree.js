// Reading a page: its accessibility tree, a single node, and elements by CSS selector.
//
// Nodes travel to the host as small objects: {parent, backend, role, name, value, secure,
// checked, pressed, selected, expanded, disabled, focused, readonly, required, invalid, level}.
// `backend` is Chrome's id of the DOM node behind the accessibility node, which is what
// actions are addressed with. A password field is marked `secure` and has no value.

import { fail, utf8Length } from './errors.js';
import { callOn, send } from './session.js';

// What a snapshot may weigh. The host refuses messages from Chrome above 1 MiB.
const SNAPSHOT_BYTES = 880 * 1024;
const MAX_PASSWORD_FIELDS = 200;

// Nodes that are not worth listing: the text inside text, line breaks and list bullets.
const SKIPPED_ROLES = new Set(['inlinetextbox', 'linebreak', 'listmarker']);

// Lower-case letters and digits of a role name: RootWebArea -> rootwebarea.
export function canonicalRole(raw) {
  return String(raw || '').replace(/[^\p{L}\p{N}]/gu, '').toLowerCase();
}

function textOf(axValue) {
  if (!axValue || axValue.value === undefined || axValue.value === null) return undefined;
  return String(axValue.value);
}

// The wire form of one accessibility node. `secure` nodes lose their value here,
// before anything else can look at it.
function toNode(ax, secure) {
  const role = secure ? 'securetextfield' : canonicalRole(ax.role && ax.role.value);
  const node = { role };
  if (ax.backendDOMNodeId !== undefined) node.backend = ax.backendDOMNodeId;
  const name = textOf(ax.name);
  if (name) node.name = name;
  if (secure) {
    node.secure = true;
  } else {
    const value = textOf(ax.value);
    if (value !== undefined) node.value = value;
  }
  for (const property of ax.properties || []) {
    const value = property.value && property.value.value;
    switch (property.name) {
      case 'checked':
      case 'pressed':
        if (value === 'true' || value === 'false' || value === 'mixed') node[property.name] = value;
        break;
      case 'selected':
      case 'disabled':
      case 'focused':
      case 'readonly':
      case 'required':
        if (value === true) node[property.name] = true;
        break;
      case 'expanded':
        if (typeof value === 'boolean') node.expanded = value;
        break;
      case 'invalid':
        if (value && value !== 'false') node.invalid = true;
        break;
      case 'level':
        if (typeof value === 'number') node.level = value;
        break;
      default:
        break;
    }
  }
  return node;
}

function attributes(list) {
  const map = {};
  for (let i = 0; i + 1 < (list || []).length; i += 2) map[list[i].toLowerCase()] = list[i + 1];
  return map;
}

export async function describe(tabId, backend) {
  const { node } = await send(tabId, 'DOM.describeNode', { backendNodeId: backend });
  return { name: node.nodeName, attrs: attributes(node.attributes) };
}

export function isPassword(described) {
  return described.name === 'INPUT' && (described.attrs.type || '').toLowerCase() === 'password';
}

// Backend ids of the password fields of the page. Chrome masks their value in the
// accessibility tree but still reports how long it is, so they are found by what they are.
async function passwordFields(tabId) {
  const found = new Set();
  let searchId;
  try {
    await send(tabId, 'DOM.getDocument', { depth: 0 });
    const search = await send(tabId, 'DOM.performSearch', { query: 'input[type="password" i]' });
    searchId = search.searchId;
    if (search.resultCount > 0) {
      const { nodeIds } = await send(tabId, 'DOM.getSearchResults', {
        searchId,
        fromIndex: 0,
        toIndex: Math.min(search.resultCount, MAX_PASSWORD_FIELDS),
      });
      for (const nodeId of nodeIds) {
        const { node } = await send(tabId, 'DOM.describeNode', { nodeId });
        found.add(node.backendNodeId);
      }
    }
  } finally {
    if (searchId) await send(tabId, 'DOM.discardSearchResults', { searchId }).catch(() => {});
  }
  return found;
}

function collapseSpace(text) {
  return text.split(/\s+/).filter(Boolean).join(' ');
}

// Text that only repeats the name of the node it is in (the text of a button, a link,
// a heading) says nothing more, and a page has a lot of them.
function repeatsParentName(ax, byId) {
  const text = collapseSpace(textOf(ax.name) || '');
  const parent = ax.parentId && byId.get(ax.parentId);
  if (!text || !parent) return false;
  return collapseSpace(textOf(parent.name) || '').includes(text);
}

// A text field whose value is nothing but bullets is a masked password, whatever the page calls it.
function looksMasked(ax) {
  const value = textOf(ax.value);
  return canonicalRole(ax.role && ax.role.value) === 'textbox' && !!value && /^[\u2022\u25cf*]+$/u.test(value);
}

// The non-ignored nodes of the page in document order, as a flat list in which
// `parent` is an index of that list.
export async function snapshot(tabId, { maxNodes = 10000 } = {}) {
  const { nodes: raw } = await send(tabId, 'Accessibility.getFullAXTree');
  let secureBackends;
  try {
    secureBackends = await passwordFields(tabId);
  } catch {
    // Without the DOM's word for it, fall back on what a masked value looks like.
    secureBackends = null;
  }
  const tab = await chrome.tabs.get(tabId);

  const byId = new Map(raw.map((n) => [n.nodeId, n]));
  const roots = raw.filter((n) => !n.parentId || !byId.has(n.parentId));
  const out = [];
  let bytes = 0;
  let truncated = false;
  // Pre-order walk; a node that is left out hands its children to its own parent.
  const stack = roots.reverse().map((n) => [n, -1]);
  while (stack.length > 0) {
    const [ax, parent] = stack.pop();
    const role = canonicalRole(ax.role && ax.role.value);
    let childParent = parent;
    let secure = false;
    if (role === 'statictext' && !ax.ignored && repeatsParentName(ax, byId)) continue;
    if (!ax.ignored && !SKIPPED_ROLES.has(role)) {
      secure = secureBackends ? secureBackends.has(ax.backendDOMNodeId) : looksMasked(ax);
      const node = toNode(ax, secure);
      if (parent >= 0) node.parent = parent;
      const size = utf8Length(JSON.stringify(node)) + 1;
      if (out.length >= maxNodes || bytes + size > SNAPSHOT_BYTES) {
        truncated = true;
        break;
      }
      bytes += size;
      childParent = out.length;
      out.push(node);
    }
    // What a password field shows inside itself only repeats its masked value.
    if (secure) continue;
    const children = (ax.childIds || []).map((id) => byId.get(id)).filter(Boolean);
    for (let i = children.length - 1; i >= 0; i--) stack.push([children[i], childParent]);
  }
  return { url: tab.url || tab.pendingUrl || '', title: tab.title || '', truncated, nodes: out };
}

// The text a person sees in an element.
const VISIBLE_TEXT = `function () {
  const text = this.innerText !== undefined ? this.innerText : this.textContent;
  return typeof text === 'string' ? text.trim().slice(0, 1000) : '';
}`;

// Roles whose content is their value, not the text inside them.
const FIELD_ROLES = new Set(['textbox', 'searchbox', 'spinbutton', 'combobox', 'slider', 'securetextfield']);

// One node by its backend id, with the text inside it. A node that is not in the
// accessibility tree (hidden or ignored) is described by the DOM instead, as its tag.
export async function readNode(tabId, backend) {
  const [partial, described] = await Promise.all([
    send(tabId, 'Accessibility.getPartialAXTree', { backendNodeId: backend, fetchRelatives: false }),
    describe(tabId, backend),
  ]);
  const secure = isPassword(described);
  const ax = (partial.nodes || []).find((n) => n.backendDOMNodeId === backend) || (partial.nodes || [])[0];
  let node;
  if (ax && !ax.ignored) {
    node = toNode(ax, secure);
  } else {
    node = { role: secure ? 'securetextfield' : canonicalRole(described.name) };
    if (secure) node.secure = true;
  }
  node.backend = backend;
  if (!secure && !FIELD_ROLES.has(node.role)) {
    const text = await callOn(tabId, backend, VISIBLE_TEXT).catch(() => '');
    if (text) node.text = text;
  }
  return node;
}

// Elements that match a CSS selector: how many, and the first `limit` of them as nodes.
export async function query(tabId, selector, limit = 6) {
  const { root } = await send(tabId, 'DOM.getDocument', { depth: 0 });
  let nodeIds;
  try {
    ({ nodeIds } = await send(tabId, 'DOM.querySelectorAll', { nodeId: root.nodeId, selector }));
  } catch (error) {
    if (error.code === 'cdp_error' && /DOM Error|selector/i.test(error.message)) {
      throw fail('invalid_selector', `'${selector}' is not a valid CSS selector`);
    }
    throw error;
  }
  const matches = [];
  for (const nodeId of nodeIds.slice(0, limit)) {
    const { node } = await send(tabId, 'DOM.describeNode', { nodeId });
    matches.push({ ...(await readNode(tabId, node.backendNodeId)), backend: node.backendNodeId });
  }
  return { count: nodeIds.length, matches };
}
