// The extension's service worker: keeps a connection to the native host and
// answers its requests.
//
// Chrome starts the host when the worker connects and ends it when the
// connection closes. While the connection is open Chrome also keeps this worker alive.

import { toWire, utf8Length } from './errors.js';
import { handle } from './methods.js';
import { releaseAll, releaseStale, setDetachHandler } from './session.js';

const HOST = 'io.github.zerodice0.a11y_autopilot';
// Version of the messages between host and extension; the host must speak the same.
const PROTOCOL = 1;
// The host refuses messages from Chrome that are longer than this.
const MAX_MESSAGE_BYTES = 1024 * 1024;
const RETRY_FIRST_MS = 1000;
const RETRY_LAST_MS = 30_000;

let port = null;
let retryMs = RETRY_FIRST_MS;
let retryTimer = null;

function post(message) {
  if (port) port.postMessage(message);
}

function scheduleReconnect() {
  clearTimeout(retryTimer);
  retryTimer = setTimeout(connect, retryMs);
  retryMs = Math.min(retryMs * 2, RETRY_LAST_MS);
}

function connect() {
  if (port) return;
  clearTimeout(retryTimer);
  let mine;
  try {
    mine = chrome.runtime.connectNative(HOST);
  } catch {
    scheduleReconnect();
    return;
  }
  port = mine;
  mine.onMessage.addListener((message) => {
    retryMs = RETRY_FIRST_MS;
    answer(mine, message);
  });
  mine.onDisconnect.addListener(() => {
    // Reading lastError marks the failure as seen; without a host there is nothing to report to.
    void chrome.runtime.lastError;
    if (port === mine) port = null;
    // The host is gone: nobody is left to operate the tabs, so Chrome's "debugging" bar goes too.
    releaseAll();
    scheduleReconnect();
  });
  mine.postMessage({
    event: 'hello',
    protocol: PROTOCOL,
    version: chrome.runtime.getManifest().version,
    browser: navigator.userAgent.match(/(?:Headless)?Chrome\/[\d.]+/)?.[0] || navigator.userAgent,
  });
}

async function answer(from, message) {
  if (!message || typeof message.id !== 'number' || typeof message.method !== 'string') return;
  const { id, method, params } = message;
  let reply;
  try {
    const result = await handle(method, params || {});
    reply = { id, result };
    if (utf8Length(JSON.stringify(reply)) > MAX_MESSAGE_BYTES) {
      reply = { id, error: { code: 'result_too_large', message: `the answer to ${method} is larger than a native message may be` } };
    }
  } catch (error) {
    reply = { id, error: toWire(error) };
  }
  if (port === from) from.postMessage(reply);
}

setDetachHandler((tab, reason) => post({ event: 'detached', tab, reason }));

chrome.runtime.onStartup.addListener(connect);
chrome.runtime.onInstalled.addListener(connect);
// A worker that stopped (the host died and the 30 second grace ran out) is started again by
// an alarm, which is what brings the connection back without anyone opening the extension.
chrome.alarms.create('reconnect', { periodInMinutes: 0.5 });
chrome.alarms.onAlarm.addListener((alarm) => {
  if (alarm.name === 'reconnect') connect();
});

releaseStale().finally(connect);
