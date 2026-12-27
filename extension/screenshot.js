// Pictures of a page, as PNG.
//
// What is on screen is copied as it is. Anything beyond that (a whole page, an element
// larger than the window) makes Chrome lay the page out at that size for a moment.

import { quadsOf, verified } from './actions.js';
import { fail } from './errors.js';
import { keep, kept, send } from './session.js';

// Chrome does not always answer for a page it is not drawing. The debugger has to come off
// the tab again, so the wait ends here and not in the host.
const CAPTURE_WAIT = 3_000;
// Base64 text per message: the host refuses messages from Chrome above 1 MiB.
const PART_CHARS = 900 * 1024;

async function tabOf(tabId) {
  const tab = await chrome.tabs.get(tabId).catch(() => {
    throw fail('no_such_tab', `there is no tab ${tabId}`);
  });
  return { url: tab.url || tab.pendingUrl || '', window: tab.windowId };
}

async function capture(tabId, options) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(fail('capture_failed', `Chrome did not draw the page within ${CAPTURE_WAIT / 1000} s`)), CAPTURE_WAIT);
  });
  const shoot = async () => {
    // A tab behind others is only drawn when something watches it. Without that, about every
    // second picture of such a tab never comes. The frames themselves are of no use here.
    await send(tabId, 'Page.enable');
    await send(tabId, 'Page.startScreencast', { format: 'jpeg', quality: 1, maxWidth: 16, maxHeight: 16 });
    return (await send(tabId, 'Page.captureScreenshot', { format: 'png', ...options })).data;
  };
  const shot = shoot();
  shot.catch(() => {});
  try {
    return await Promise.race([shot, late]);
  } finally {
    clearTimeout(timer);
    await send(tabId, 'Page.stopScreencast').catch(() => {});
  }
}

// The box around an element, scrolled into view, in CSS pixels of the window.
async function boxOf(tabId, params) {
  await verified(tabId, params);
  const quads = await quadsOf(tabId, params.backend);
  const xs = quads.flatMap((q) => [q[0], q[2], q[4], q[6]]);
  const ys = quads.flatMap((q) => [q[1], q[3], q[5], q[7]]);
  const [x, y] = [Math.min(...xs), Math.min(...ys)];
  const box = { x, y, width: Math.max(...xs) - x, height: Math.max(...ys) - y };
  if (!(box.width >= 1 && box.height >= 1)) throw fail('not_visible', 'the element has no visible area');
  return box;
}

export async function screenshot(tabId, params) {
  const before = await tabOf(tabId);
  const { state } = await chrome.windows.get(before.window);
  if (state === 'minimized') {
    throw fail('window_minimized', `tab ${tabId} is in a minimized window, which Chrome does not draw; browser_observe and browser_run still work, and a screenshot needs the user to restore the window`);
  }
  const box = params.backend === undefined ? null : await boxOf(tabId, params);
  const { cssVisualViewport: view, cssContentSize: content, cssLayoutViewport: css, layoutViewport: device } = await send(tabId, 'Page.getLayoutMetrics');
  const pixelRatio = device.clientWidth / css.clientWidth || 1;

  // The part of the page to lay out, when it is not all on screen.
  let area = null;
  if (params.fullPage) {
    area = { x: 0, y: 0, width: content.width, height: content.height };
  } else if (box && !(box.x >= 0 && box.y >= 0 && box.x + box.width <= view.clientWidth && box.y + box.height <= view.clientHeight)) {
    area = { ...box, x: box.x + view.pageX, y: box.y + view.pageY };
  }
  let options = {};
  if (area) {
    const scale = Math.min(1, params.maxWidth / (area.width * pixelRatio), params.maxHeight / (area.height * pixelRatio));
    options = { captureBeyondViewport: true, clip: { ...area, scale } };
  }
  const data = await capture(tabId, options);
  const after = await tabOf(tabId);
  if (data.length > PART_CHARS) keep(tabId, data);
  const { width, height } = area || box || { width: css.clientWidth, height: css.clientHeight };
  return {
    urls: [before.url, after.url],
    // What the picture shows, in CSS pixels; `crop` is where that is in what was drawn.
    width,
    height,
    crop: area ? null : box,
    pixelRatio,
    length: data.length,
    data: data.slice(0, PART_CHARS),
  };
}

// More of the last picture of the tab, from a position in its Base64 text.
export function screenshotPart(tabId, from) {
  return { data: (kept(tabId) || '').slice(from, from + PART_CHARS) };
}
