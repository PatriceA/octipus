/**
 * Octi Browser Bridge — Service Worker (background.js)
 *
 * Maintains a WebSocket connection to Octipus backend and dispatches
 * commands to content scripts or Chrome APIs.
 */

const DEFAULT_BACKEND_URL = 'ws://localhost:3005/ws/browser-bridge';
const RECONNECT_DELAY_MS = 5000;
const COMMAND_TIMEOUT_MS = 30000;
const HEARTBEAT_INTERVAL_MS = 20000;

let ws = null;
let connected = false;
let reconnectTimer = null;
let heartbeatTimer = null;
let apiKey = '';
let backendUrl = DEFAULT_BACKEND_URL;

// Console log buffer for capture
let consoleBuffer = [];
const MAX_CONSOLE_ENTRIES = 200;

// Network request buffer for monitoring
let networkBuffer = [];
const MAX_NETWORK_ENTRIES = 500;

// ── Connection Management ──────────────────────────────────────────

async function loadSettings() {
  const data = await chrome.storage.local.get(['apiKey', 'backendUrl', 'autoConnect']);
  apiKey = data.apiKey || '';
  backendUrl = data.backendUrl || DEFAULT_BACKEND_URL;
  return data;
}

async function connect() {
  if (ws && (ws.readyState === WebSocket.OPEN || ws.readyState === WebSocket.CONNECTING)) {
    return;
  }

  await loadSettings();

  if (!apiKey) {
    updateBadge('!', '#FF0000');
    broadcastStatus({ connected: false, error: 'No API key configured' });
    return;
  }

  try {
    ws = new WebSocket(`${backendUrl}?token=${encodeURIComponent(apiKey)}`);

    ws.onopen = () => {
      connected = true;
      updateBadge('ON', '#4CAF50');
      // Do NOT send the connect handshake yet. The server authenticates the
      // token asynchronously (API-token DB lookup) and only then emits
      // {type:'ready'}; messages sent before that are dropped. Wait for
      // 'ready' (handled in handleBackendMessage) before handshaking.
      broadcastStatus({ connected: true });
      startHeartbeat();
      console.log('[Octi] Socket open, awaiting server ready…');
    };

    ws.onmessage = (event) => {
      try {
        const msg = JSON.parse(event.data);
        handleBackendMessage(msg);
      } catch (err) {
        console.error('[Octi] Failed to parse message:', err);
      }
    };

    ws.onclose = (event) => {
      connected = false;
      ws = null;
      stopHeartbeat();
      updateBadge('OFF', '#9E9E9E');
      broadcastStatus({ connected: false });
      console.log('[Octi] Disconnected:', event.code, event.reason);

      // Auto-reconnect unless explicitly disconnected
      if (event.code !== 4000) {
        scheduleReconnect();
      }
    };

    ws.onerror = (err) => {
      console.error('[Octi] WebSocket error:', err);
    };
  } catch (err) {
    console.error('[Octi] Connection failed:', err);
    scheduleReconnect();
  }
}

function disconnect() {
  if (reconnectTimer) {
    clearTimeout(reconnectTimer);
    reconnectTimer = null;
  }
  stopHeartbeat();
  if (ws) {
    ws.close(4000, 'User disconnected');
    ws = null;
  }
  connected = false;
  updateBadge('OFF', '#9E9E9E');
  broadcastStatus({ connected: false });
}

function scheduleReconnect() {
  if (reconnectTimer) return;
  reconnectTimer = setTimeout(() => {
    reconnectTimer = null;
    connect();
  }, RECONNECT_DELAY_MS);
}

function startHeartbeat() {
  stopHeartbeat();
  heartbeatTimer = setInterval(() => {
    if (ws && ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: 'ping' }));
    }
  }, HEARTBEAT_INTERVAL_MS);
}

function stopHeartbeat() {
  if (heartbeatTimer) {
    clearInterval(heartbeatTimer);
    heartbeatTimer = null;
  }
}

// ── Command Handling ───────────────────────────────────────────────

async function handleBackendMessage(msg) {
  if (msg.type === 'pong') return;
  if (msg.type === 'element_sent') {
    showPickResult(msg.tabs > 0, msg.tabs > 0
      ? 'Element sent. Add it from your open Octipus chat.'
      : 'Element not delivered: no Octipus tab is open.');
    return;
  }

  // Server finished authenticating the token — now safe to handshake.
  if (msg.type === 'ready') {
    const tabs = await chrome.tabs.query({});
    const protection=await chrome.storage.local.get(['octipusLoginProtected','octipusLoginUnsafe','octipusLoginWorkspaceId','octipusBrowserId']);
    if(!protection.octipusBrowserId){protection.octipusBrowserId=crypto.randomUUID();await chrome.storage.local.set({octipusBrowserId:protection.octipusBrowserId});}
    ws.send(JSON.stringify({
      type: 'connect',
      capabilities: ['fill_login'],
      browserId:protection.octipusBrowserId,
      loginProtected:protection.octipusLoginProtected===true,
      loginWorkspaceId:protection.octipusLoginWorkspaceId,
      loginUnsafe:protection.octipusLoginUnsafe===true,
      version: chrome.runtime.getManifest().version,
      tabCount: tabs.length,
      userAgent: navigator.userAgent,
    }));
    console.log('[Octi] Authenticated, sent connect handshake');
    return;
  }

  if (msg.type === 'command') {
    const { id, command, params, own } = msg;
    try {
      const result = await executeCommand(command, params || {}, own);
      sendResult(id, result);
    } catch (err) {
      sendResult(id, null, err.message || String(err));
    }
  }
}

function sendResult(commandId, result, error) {
  if (!ws || ws.readyState !== WebSocket.OPEN) return;
  ws.send(JSON.stringify({
    type: 'result',
    id: commandId,
    result: error ? undefined : result,
    error: error || undefined,
  }));
}

// The queue survives WebSocket reconnects in this service worker. Credential
// protection checks and execution must be atomic with respect to other commands.
let browserCommandTail=Promise.resolve();
function executeCommand(command,params,own){
  const run=browserCommandTail.catch(()=>{}).then(()=>executeCommandNow(command,params,own));
  browserCommandTail=run;
  return run;
}
async function executeCommandNow(command, params, own) {
  ownAddresses = own || { ports: [], origins: [] };
  if (isOwn(params.url) || (command === 'set_cookies' && isSessionCookie(params.name))) throw new Error(OWN_PAGE);
  const protection=await chrome.storage.local.get(['octipusLoginProtected','octipusLoginUnsafe','octipusLoginWorkspaceId']);
  const unsafe=command==='evaluate'||(command==='navigate'&&!/^https?:/i.test(params.url||''));
  if(protection.octipusLoginProtected&&(unsafe||['screenshot','capture_page','get_cookies','set_cookies','get_storage','set_storage','get_network','get_console'].includes(command)))throw new Error('Saved Login browser protection refuses scripts and raw captures');
  if(unsafe)await chrome.storage.local.set({octipusLoginUnsafe:true});

  switch (command) {
    // ── Original commands ──
    case 'navigate':       return cmdNavigate(params);
    case 'screenshot':     return cmdScreenshot(params);
    case 'capture_page':   return cmdCapturePage(params);
    case 'observe':       return cmdObserve(params);
    case 'extract_content': return cmdExtractContent(params);
    case 'click':          return cmdClick(params);
    case 'fill_login':     return cmdFillLogin(params);
    case 'fill':           return cmdFill(params);
    case 'evaluate':       return cmdEvaluate(params);
    case 'get_tabs':       return cmdGetTabs(params);
    case 'get_cookies':    return cmdGetCookies(params);

    // ── New: Tab management ──
    case 'new_tab':        return cmdNewTab(params);
    case 'close_tab':      return cmdCloseTab(params);
    case 'select_tab':     return cmdSelectTab(params);

    // ── New: Element interactions ──
    case 'hover':          return cmdHover(params);
    case 'select':         return cmdSelect(params);
    case 'press_key':      return cmdPressKey(params);
    case 'scroll':         return cmdScroll(params);
    case 'drag':           return cmdDrag(params);

    // ── New: Waiting & detection ──
    case 'wait_for':       return cmdWaitFor(params);
    case 'highlight':      return cmdHighlight(params);

    // ── New: Storage & state ──
    case 'get_storage':    return cmdGetStorage(params);
    case 'set_storage':    return cmdSetStorage(params);
    case 'set_cookies':    return cmdSetCookies(params);

    // ── New: Monitoring ──
    case 'get_console':    return cmdGetConsole(params);
    case 'get_network':    return cmdGetNetwork(params);

    // ── New: Dialog handling ──
    case 'handle_dialog':  return cmdHandleDialog(params);

    default:
      throw new Error(`Unknown command: ${command}`);
  }
}

// ── Command Implementations ────────────────────────────────────────

// Octipus itself is off limits: there a click is the person's own, also on an
// approval. The server names its addresses with each command; the address this
// extension connects to is one of them. Commands run one at a time.
const OWN_PAGE = 'This is Octipus itself. The browser tools do not act on it, whatever is allowed: only a person uses it there. For another page open a new tab, or name the tabId.';
let ownAddresses = { ports: [], origins: [] };

/** Endings of names that only a home, an office or a private network gives. */
const LOCAL_NAMES = ['.localhost', '.local', '.localdomain', '.lan', '.home', '.home.arpa', '.internal', '.intranet', '.corp', '.fritz.box', '.ts.net'];

/** The host in its one spelling and the port, or null for no web address.
 *  The server has the same rules: rust/crates/octipus-tools/src/own_address.rs. */
function addressOf(text) {
  const bare = String(text || '').trim().replace(/^((blob|view-source|filesystem):)+/i, '');
  // A browser completes `localhost:3005` to an address.
  return webAddress(bare) || (bare.includes('://') ? null : webAddress(`http://${bare}`));
}

function webAddress(text) {
  let url;
  try {
    url = new URL(text);
  } catch {
    return null;
  }
  const port = { 'http:': 80, 'ws:': 80, 'https:': 443, 'wss:': 443 }[url.protocol];
  if (!port) return null;
  let host = url.hostname.toLowerCase().replace(/^\[|\]$/g, '').replace(/\.+$/, '');
  const mapped = /^::ffff:([0-9a-f]{1,4}):([0-9a-f]{1,4})$/.exec(host);
  if (mapped) {
    const [high, low] = mapped.slice(1).map((part) => parseInt(part, 16));
    host = [high >> 8, high & 255, low >> 8, low & 255].join('.');
  }
  return { host, port: Number(url.port) || port };
}

function isLoopback(host) {
  return host === 'localhost' || host.endsWith('.localhost') || /^127\.\d+\.\d+\.\d+$/.test(host)
    || host === '0.0.0.0' || host === '::' || host === '::1';
}

/** Whether a host can be the server's machine without being configured: an IP
 *  address or a name no public site has. */
function isUnnamed(host) {
  return !host.includes('.') || /^\d+\.\d+\.\d+\.\d+$/.test(host) || LOCAL_NAMES.some((end) => host.endsWith(end));
}

function isOwn(text) {
  const at = addressOf(text);
  if (!at) return false;
  const origins = [...ownAddresses.origins, addressOf(backendUrl)].filter(Boolean);
  if (ownAddresses.ports.includes(at.port) && (isUnnamed(at.host) || origins.some((own) => own.host === at.host))) return true;
  const web = at.port === 80 || at.port === 443;
  return origins.some((own) => isLoopback(own.host)
    ? isLoopback(at.host) && at.port === own.port
    : at.host === own.host && (web || at.port === own.port));
}

function isSessionCookie(name) {
  return String(name || '').toLowerCase().includes('session_token');
}

/** A page kept a command waiting. */
class NoAnswer extends Error {
  constructor() {
    super('The page does not answer');
  }
}

/** `promise`, at most `ms`. Commands run one after the other: a page that never
 *  answers must not hold up the ones after it. */
async function inTime(promise, ms) {
  let timer;
  const late = new Promise((_, reject) => {
    timer = setTimeout(() => reject(new NoAnswer()), ms);
  });
  try {
    return await Promise.race([promise, late]);
  } finally {
    clearTimeout(timer);
  }
}

/** Refuse a tab that shows Octipus, in a frame too. The checked document is
 *  kept: what the tab shows later is not what was checked. */
async function keepOffOwn(tab) {
  if (isOwn(tab.url) || isOwn(tab.pendingUrl)) throw new Error(OWN_PAGE);
  let frames = [];
  try {
    frames = await inTime(chrome.scripting.executeScript({
      target: { tabId: tab.id, allFrames: true },
      injectImmediately: true,
      func: () => [location.href, self.origin],
    }), 3000);
  } catch (err) {
    if (err instanceof NoAnswer) throw new Error(`${err.message}, so nobody can tell what it shows. Open another page in a new tab.`);
    // A page no script may enter (chrome://, an error page).
    tab.unreachable = /error page/i.test(err.message);
  }
  // The origin of a sandboxed frame reads 'null'.
  const shown = frames.flatMap((f) => f.result || []).filter((text) => text !== 'null');
  if (shown.some(isOwn)) throw new Error(OWN_PAGE);
  tab.checkedDocument = frames.find((f) => f.frameId === 0)?.documentId;
  return tab;
}

/** Where a script of a command runs: the document that was checked. */
function scriptTarget(tab) {
  if (!tab.checkedDocument) throw new Error('No script can run on this page');
  return { tabId: tab.id, documentIds: [tab.checkedDocument] };
}

/** How long a command waits for a page: the server gives it 30 seconds. */
const ANSWER_MS = 25000;

/** What `func` gives back in the checked document of `tab`, once that is ready.
 *  The wait is a script that does nothing: one that ran out of time may still
 *  run later. `args` can depend on the time that is left. */
async function runScript(tab, func, args) {
  const target = scriptTarget(tab);
  const end = Date.now() + ANSWER_MS;
  await inTime(chrome.scripting.executeScript({ target, func: () => true }), ANSWER_MS);
  const left = end - Date.now();
  if (typeof args === 'function') args = args(left);
  try {
    return await inTime(chrome.scripting.executeScript({ target, func, args }), left);
  } catch (err) {
    if (err instanceof NoAnswer) throw new Error('The page did not answer in time. The action may have happened.');
    throw err;
  }
}

async function getTargetTab(params) {
  return keepOffOwn(await namedTab(params));
}

async function namedTab({ tabId }) {
  if (tabId) return chrome.tabs.get(tabId);
  const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
  if (!tab) throw new Error('No active tab found');
  return tab;
}

/** Tabs this extension opened. */
const openedTabs = new Set();

/** The tab to close or to send elsewhere. That does nothing with what a frame
 *  shows, so its own address decides, and a page that does not answer can go. */
async function tabToLeave(params) {
  const tab = await namedTab(params);
  if (isOwn(tab.url) || isOwn(tab.pendingUrl)) throw new Error(OWN_PAGE);
  if (!tab.url && !tab.pendingUrl && !openedTabs.has(tab.id)) {
    throw new Error('Nobody can tell what this tab shows. Open another page in a new tab.');
  }
  return tab;
}

// ── Original Commands ──

/** `ms` pass, or less when `complete` and the tab's page has loaded. Fails as
 *  soon as the tab closes. */
function pause(tabId, ms, complete) {
  return new Promise((resolve, reject) => {
    const done = (end, value) => {
      clearTimeout(timer);
      chrome.tabs.onUpdated.removeListener(updated);
      chrome.tabs.onRemoved.removeListener(removed);
      end(value);
    };
    const updated = (id, { status }) => {
      if (complete && id === tabId && status === 'complete') done(resolve);
    };
    const removed = (id) => {
      if (id === tabId) done(reject, new Error('The tab was closed'));
    };
    chrome.tabs.onUpdated.addListener(updated);
    chrome.tabs.onRemoved.addListener(removed);
    const timer = setTimeout(() => done(resolve), ms);
  });
}

/** Until the tab's page has loaded, at most `ms`. */
function loaded(tabId, ms) {
  return pause(tabId, ms, true);
}

async function cmdNavigate({ url, tabId }) {
  if (!url) throw new Error('Missing url parameter');
  const tab = await tabToLeave({ tabId });
  const updated = await chrome.tabs.update(tab.id, { url });
  await loaded(tab.id, ANSWER_MS);
  const finalTab = await chrome.tabs.get(tab.id);
  if (isOwn(finalTab.url) || isOwn(finalTab.pendingUrl)) {
    // The page asked for sent the browser on to Octipus.
    await chrome.tabs.update(tab.id, { url: 'about:blank' });
    throw new Error(OWN_PAGE);
  }
  return { url: finalTab.url, title: finalTab.title, tabId: tab.id };
}

async function cmdScreenshot({ tabId, format }) {
  return picture(await getTargetTab({ tabId }), format);
}

/** What the checked `tab` shows, in front. */
async function picture(tab, format) {
  await chrome.windows.update(tab.windowId, { focused: true });
  await chrome.tabs.update(tab.id, { active: true });
  await new Promise(r => setTimeout(r, 200));
  const dataUrl = await inTime(chrome.tabs.captureVisibleTab(tab.windowId, {
    format: format || 'png',
    quality: 80,
  }), 5000);
  // The page may have moved on, or another tab come to the front, before the picture was taken.
  const [shown] = await chrome.tabs.query({ active: true, windowId: tab.windowId });
  if (!shown || shown.id !== tab.id) throw new Error('Another tab came to the front');
  await keepOffOwn(shown);
  return { image: dataUrl, tabId: tab.id, url: tab.url, title: tab.title };
}

/** A picture of a page, taken in a tab of its own. The tab closes here, so also
 *  when the server gave up or went away. The server waits 30 seconds. */
async function cmdCapturePage({ url, settle = 0 }) {
  if (!url) throw new Error('Missing url parameter');
  // Later commands wait for this one, so it may not be told to wait for long.
  if (!(settle >= 0 && settle <= 5000)) throw new Error('settle must be 0 to 5000 milliseconds');
  if (!/^https?:\/\//i.test(url)) throw new Error('Only http and https pages can be captured');
  let [front] = await chrome.tabs.query({ active: true, currentWindow: true });
  const tab = await chrome.tabs.create({ url, active: true });
  const inFront = () => chrome.tabs.query({ active: true, windowId: tab.windowId });
  try {
    await loaded(tab.id, 20000);
    await pause(tab.id, settle);
    const checked = await getTargetTab({ tabId: tab.id });
    if (checked.unreachable) throw new Error('The page could not be reached');
    // The person may have gone to another tab: that is where they want to be.
    const [now] = await inFront();
    if (now && now.id !== tab.id) front = now;
    return await picture(checked);
  } finally {
    const [now] = await inFront().catch(() => []);
    await inTime(chrome.tabs.remove(tab.id), 3000).catch(() => {});
    if (front && now?.id === tab.id) await chrome.tabs.update(front.id, { active: true }).catch(() => {});
  }
}

async function cmdExtractContent({ tabId, selector }) {
  const protection=await chrome.storage.local.get('octipusLoginProtected');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, extractPageContent, [selector || null,protection.octipusLoginProtected===true]);
  if (!results || !results[0]) throw new Error('Content extraction failed');
  return results[0].result;
}

async function cmdClick({ selector, tabId, doubleClick }) {
  if (!selector) throw new Error('Missing selector parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, clickElement, [selector, !!doubleClick]);
  if (!results || !results[0]) throw new Error('Click execution failed');
  return results[0].result;
}

async function cmdFill({ selector, value, tabId }) {
  if (!selector) throw new Error('Missing selector parameter');
  if (value === undefined) throw new Error('Missing value parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, fillElement, [selector, value]);
  if (!results || !results[0]) throw new Error('Fill execution failed');
  return results[0].result;
}

async function cmdEvaluate({ expression, tabId }) {
  if (!expression) throw new Error('Missing expression parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, evaluateExpression, [expression]);
  if (!results || !results[0]) throw new Error('Evaluate execution failed');
  return results[0].result;
}

async function cmdGetTabs() {
  const tabs = await chrome.tabs.query({});
  return {
    tabs: tabs.map(t => ({
      id: t.id,
      url: t.url,
      title: t.title,
      active: t.active,
      windowId: t.windowId,
    })),
  };
}

async function cmdGetCookies({ domain }) {
  if (!domain) throw new Error('Missing domain parameter');
  const cookies = await chrome.cookies.getAll({ domain });
  return {
    cookies: cookies.filter(c => !isSessionCookie(c.name)).map(c => ({
      name: c.name,
      value: c.value,
      domain: c.domain,
      path: c.path,
      secure: c.secure,
      httpOnly: c.httpOnly,
      expirationDate: c.expirationDate,
    })),
  };
}

// ── New: Tab Management ──

async function cmdNewTab({ url, active }) {
  const tab = await chrome.tabs.create({
    url: url || 'about:blank',
    active: active !== false,
  });
  openedTabs.add(tab.id);
  // If URL provided, wait for load
  if (url) {
    await loaded(tab.id, ANSWER_MS);
  }
  const finalTab = await chrome.tabs.get(tab.id);
  if (isOwn(finalTab.url) || isOwn(finalTab.pendingUrl)) {
    await chrome.tabs.remove(tab.id);
    throw new Error(OWN_PAGE);
  }
  return { tabId: finalTab.id, url: finalTab.url, title: finalTab.title };
}

async function cmdCloseTab({ tabId }) {
  const tab = await tabToLeave({ tabId });
  await inTime(chrome.tabs.remove(tab.id), 3000);
  return { closed: true, tabId: tab.id };
}

async function cmdSelectTab({ tabId }) {
  if (!tabId) throw new Error('Missing tabId parameter');
  const tab = await getTargetTab({ tabId });
  await chrome.tabs.update(tab.id, { active: true });
  await chrome.windows.update(tab.windowId, { focused: true });
  return { tabId: tab.id, url: tab.url, title: tab.title };
}

// ── New: Element Interactions ──

async function cmdHover({ selector, tabId }) {
  if (!selector) throw new Error('Missing selector parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, hoverElement, [selector]);
  if (!results || !results[0]) throw new Error('Hover execution failed');
  return results[0].result;
}

async function cmdSelect({ selector, value, tabId }) {
  if (!selector) throw new Error('Missing selector parameter');
  if (value === undefined) throw new Error('Missing value parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, selectOption, [selector, value]);
  if (!results || !results[0]) throw new Error('Select execution failed');
  return results[0].result;
}

async function cmdPressKey({ key, tabId, modifiers }) {
  if (!key) throw new Error('Missing key parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, pressKey, [key, modifiers || {}]);
  if (!results || !results[0]) throw new Error('Key press execution failed');
  return results[0].result;
}

async function cmdScroll({ direction, amount, selector, tabId }) {
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, scrollPage, [direction || 'down', amount || 500, selector || null]);
  if (!results || !results[0]) throw new Error('Scroll execution failed');
  return results[0].result;
}

async function cmdDrag({ sourceSelector, targetSelector, tabId }) {
  if (!sourceSelector) throw new Error('Missing sourceSelector parameter');
  if (!targetSelector) throw new Error('Missing targetSelector parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, dragElement, [sourceSelector, targetSelector]);
  if (!results || !results[0]) throw new Error('Drag execution failed');
  return results[0].result;
}

// ── New: Waiting & Detection ──

async function cmdWaitFor({ selector, text, timeout, tabId }) {
  if (!selector && !text) throw new Error('Missing selector or text parameter');
  const tab = await getTargetTab({ tabId });
  const timeoutMs = (left) => Math.max(0, Math.min(timeout || 10000, left - 1000));

  const results = await runScript(tab, waitForElement, (left) => [selector || null, text || null, timeoutMs(left)]);
  if (!results || !results[0]) throw new Error('Wait execution failed');
  return results[0].result;
}

async function cmdHighlight({ selector, color, duration, tabId }) {
  if (!selector) throw new Error('Missing selector parameter');
  const tab = await getTargetTab({ tabId });
  // Use the content script for highlighting
  try {
    await inTime(chrome.tabs.sendMessage(tab.id, {
      type: 'highlight',
      selector,
      color: color || 'rgba(66, 133, 244, 0.3)',
      duration: duration || 2000,
    }, { documentId: scriptTarget(tab).documentIds[0] }), 3000);
    return { success: true, selector };
  } catch {
    // Fallback via executeScript if content script not loaded
    const results = await runScript(tab, highlightElementInPage, [selector, color || 'rgba(66, 133, 244, 0.3)', duration || 2000]);
    if (!results || !results[0]) throw new Error('Highlight failed');
    return results[0].result;
  }
}

// ── New: Storage & State ──

async function cmdGetStorage({ storageType, key, tabId }) {
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, getStorage, [storageType || 'local', key || null]);
  if (!results || !results[0]) throw new Error('Storage read failed');
  return results[0].result;
}

async function cmdSetStorage({ storageType, key, value, tabId }) {
  if (!key) throw new Error('Missing key parameter');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, setStorage, [storageType || 'local', key, value]);
  if (!results || !results[0]) throw new Error('Storage write failed');
  return results[0].result;
}

async function cmdSetCookies({ name, value, url, domain, path, secure, httpOnly, expirationDate }) {
  if (!name || value === undefined) throw new Error('Missing name or value parameter');
  if (!url && !domain) throw new Error('Missing url or domain parameter');
  const details = { name, value };
  if (url) details.url = url;
  if (domain) details.domain = domain;
  if (path) details.path = path;
  if (secure !== undefined) details.secure = secure;
  if (httpOnly !== undefined) details.httpOnly = httpOnly;
  if (expirationDate) details.expirationDate = expirationDate;
  const cookie = await chrome.cookies.set(details);
  return { success: true, cookie };
}

// ── New: Monitoring ──

async function cmdGetConsole({ level, clear, tabId }) {
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, getConsoleLogs, [level || null, !!clear]);
  if (!results || !results[0]) throw new Error('Console capture failed');
  return results[0].result;
}

async function cmdGetNetwork({ filter, clear, tabId }) {
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, getNetworkRequests, [filter || null, !!clear]);
  if (!results || !results[0]) throw new Error('Network capture failed');
  return results[0].result;
}

// ── New: Dialog Handling ──

async function cmdHandleDialog({ action, text, tabId }) {
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, setupDialogHandler, [action || 'accept', text || null]);
  if (!results || !results[0]) throw new Error('Dialog handler setup failed');
  return results[0].result;
}

// ── Element picker (popup button) ──────────────────────────────────

let picking = false;

function showPickResult(ok, title) {
  chrome.action.setTitle({ title });
  updateBadge(ok ? '\u2713' : '!', ok ? '#4CAF50' : '#FF0000');
  setTimeout(() => {
    chrome.action.setTitle({ title: '' });
    updateBadge(connected ? 'ON' : 'OFF', connected ? '#4CAF50' : '#9E9E9E');
  }, 4000);
}

async function loginProtected() {
  return (await chrome.storage.local.get('octipusLoginProtected')).octipusLoginProtected === true;
}

/** The person picks an element of the active tab; it goes to their Octipus chat. */
async function pickForChat() {
  if (picking) return;
  picking = true;
  try {
    if (!ws || ws.readyState !== WebSocket.OPEN) throw new Error('Not connected to Octipus');
    const refusal = 'Saved Login browser protection refuses raw captures';
    if (await loginProtected()) throw new Error(refusal);
    const [tab] = await chrome.tabs.query({ active: true, lastFocusedWindow: true });
    const target = { tabId: tab.id };
    await inTime(chrome.scripting.executeScript({ target, func: () => true }), ANSWER_MS);
    const [picked] = await chrome.scripting.executeScript({ target, func: pickElementInPage });
    const element = picked && picked.result;
    if (!element) return; // Escape
    let screenshot;
    const [now] = await chrome.tabs.query({ active: true, windowId: tab.windowId });
    // Another tab in front would be captured instead.
    if (now && now.id === tab.id) {
      const shot = await inTime(chrome.tabs.captureVisibleTab(tab.windowId, { format: 'png' }), 5000);
      screenshot = await cropImage(shot, element.rect, element.scale);
    }
    // A login may have been filled while the person was choosing.
    if (await loginProtected()) throw new Error(refusal);
    const { rect, scale, ...rest } = element;
    ws.send(JSON.stringify({ type: 'element_picked', element: rest, screenshot }));
  } catch (err) {
    console.warn('[Octi] Element picker:', err);
    showPickResult(false, `Element not sent: ${err.message || err}`);
  } finally {
    picking = false;
  }
}

/** The part of `dataUrl` inside `rect` (CSS pixels), at most ~1.5 MB. */
async function cropImage(dataUrl, rect, scale) {
  const full = await createImageBitmap(await (await fetch(dataUrl)).blob());
  const x = Math.max(0, Math.floor(rect.x * scale));
  const y = Math.max(0, Math.floor(rect.y * scale));
  const width = Math.min(full.width - x, Math.ceil(rect.width * scale));
  const height = Math.min(full.height - y, Math.ceil(rect.height * scale));
  if (width <= 0 || height <= 0) return undefined;
  for (let shrink = 1; shrink <= 8; shrink *= 2) {
    const canvas = new OffscreenCanvas(Math.ceil(width / shrink), Math.ceil(height / shrink));
    canvas.getContext('2d').drawImage(full, x, y, width, height, 0, 0, canvas.width, canvas.height);
    const blob = await canvas.convertToBlob({ type: 'image/png' });
    if (blob.size > 1_400_000) continue;
    const bytes = new Uint8Array(await blob.arrayBuffer());
    let binary = '';
    for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
    return `data:image/png;base64,${btoa(binary)}`;
  }
  return undefined;
}

// ── Injected Functions (run in page context via executeScript) ──────

function extractPageContent(selector,protectLogin=false) {
  const root = selector ? document.querySelector(selector) : document.body;
  if (!root) return { error: `Element not found: ${selector}` };

  return {
    url: window.location.href,
    title: document.title,
    text: root.innerText?.slice(0, 50000),
    links: [...root.querySelectorAll('a[href]')].slice(0, 200).map(a => ({
      href: a.href,
      text: (a.textContent || '').trim().slice(0, 100),
    })),
    forms: [...root.querySelectorAll('form')].slice(0, 20).map(f => ({
      action: f.action,
      method: f.method,
      inputs: [...f.querySelectorAll('input,select,textarea')].map(i => ({
        name: i.name || i.id,
        type: i.type,
        placeholder: i.placeholder,
        value: protectLogin?'[REDACTED_LOGIN_FIELD]':i.type === 'password' ? '***' : (i.value || '').slice(0, 100),
      })),
    })),
    meta: {
      description: document.querySelector('meta[name="description"]')?.content,
      canonical: document.querySelector('link[rel="canonical"]')?.href,
    },
  };
}

function clickElement(selector, doubleClick) {
  const el = document.querySelector(selector);
  if (!el) return { success: false, error: `Element not found: ${selector}` };
  el.scrollIntoView({ behavior: 'instant', block: 'center' });
  if (doubleClick) {
    el.dispatchEvent(new MouseEvent('dblclick', { bubbles: true, cancelable: true }));
  } else {
    el.click();
  }
  return { success: true, tag: el.tagName, text: (el.textContent || '').trim().slice(0, 100) };
}

function fillElement(selector, value) {
  const el = document.querySelector(selector);
  if (!el) return { success: false, error: `Element not found: ${selector}` };
  el.scrollIntoView({ behavior: 'instant', block: 'center' });
  el.focus();
  el.value = '';
  el.value = value;
  el.dispatchEvent(new Event('input', { bubbles: true }));
  el.dispatchEvent(new Event('change', { bubbles: true }));
  return { success: true, tag: el.tagName, name: el.name || el.id };
}

function evaluateExpression(expression) {
  try {
    const result = eval(expression);
    if (result === undefined) return { result: 'undefined' };
    if (result === null) return { result: 'null' };
    if (typeof result === 'function') return { result: `[Function: ${result.name}]` };
    try {
      return { result: JSON.parse(JSON.stringify(result)) };
    } catch {
      return { result: String(result) };
    }
  } catch (err) {
    return { error: err.message };
  }
}

// ── New Injected Functions ──

function hoverElement(selector) {
  const el = document.querySelector(selector);
  if (!el) return { success: false, error: `Element not found: ${selector}` };
  el.scrollIntoView({ behavior: 'instant', block: 'center' });
  el.dispatchEvent(new MouseEvent('mouseenter', { bubbles: true }));
  el.dispatchEvent(new MouseEvent('mouseover', { bubbles: true }));
  el.dispatchEvent(new MouseEvent('mousemove', { bubbles: true }));
  return { success: true, tag: el.tagName, text: (el.textContent || '').trim().slice(0, 100) };
}

function selectOption(selector, value) {
  const el = document.querySelector(selector);
  if (!el) return { success: false, error: `Element not found: ${selector}` };
  if (el.tagName !== 'SELECT') return { success: false, error: `Element is not a <select>: ${el.tagName}` };

  // Try value match first, then text match
  let found = false;
  for (const opt of el.options) {
    if (opt.value === value || opt.textContent.trim() === value) {
      el.value = opt.value;
      found = true;
      break;
    }
  }
  if (!found) return { success: false, error: `Option not found: ${value}`, options: [...el.options].map(o => o.textContent.trim()) };

  el.dispatchEvent(new Event('change', { bubbles: true }));
  el.dispatchEvent(new Event('input', { bubbles: true }));
  return { success: true, selectedValue: el.value, selectedText: el.selectedOptions[0]?.textContent?.trim() };
}

function pressKey(key, modifiers) {
  const target = document.activeElement || document.body;
  const eventInit = {
    key,
    code: key.length === 1 ? `Key${key.toUpperCase()}` : key,
    bubbles: true,
    cancelable: true,
    ctrlKey: !!modifiers.ctrl,
    shiftKey: !!modifiers.shift,
    altKey: !!modifiers.alt,
    metaKey: !!modifiers.meta,
  };
  target.dispatchEvent(new KeyboardEvent('keydown', eventInit));
  target.dispatchEvent(new KeyboardEvent('keypress', eventInit));
  if (key.length === 1) {
    target.dispatchEvent(new InputEvent('input', { data: key, inputType: 'insertText', bubbles: true }));
  }
  target.dispatchEvent(new KeyboardEvent('keyup', eventInit));
  return { success: true, key, target: target.tagName };
}

function scrollPage(direction, amount, selector) {
  let target = document;
  let el = null;

  if (selector) {
    el = document.querySelector(selector);
    if (!el) return { success: false, error: `Element not found: ${selector}` };
    el.scrollIntoView({ behavior: 'smooth', block: 'center' });
    return { success: true, scrolledTo: selector };
  }

  const opts = { behavior: 'smooth' };
  switch (direction) {
    case 'up':    window.scrollBy({ top: -amount, ...opts }); break;
    case 'down':  window.scrollBy({ top: amount, ...opts }); break;
    case 'left':  window.scrollBy({ left: -amount, ...opts }); break;
    case 'right': window.scrollBy({ left: amount, ...opts }); break;
    case 'top':   window.scrollTo({ top: 0, ...opts }); break;
    case 'bottom': window.scrollTo({ top: document.body.scrollHeight, ...opts }); break;
  }

  return {
    success: true,
    direction,
    scrollY: window.scrollY,
    scrollX: window.scrollX,
    pageHeight: document.body.scrollHeight,
  };
}

function dragElement(sourceSelector, targetSelector) {
  const source = document.querySelector(sourceSelector);
  const target = document.querySelector(targetSelector);
  if (!source) return { success: false, error: `Source not found: ${sourceSelector}` };
  if (!target) return { success: false, error: `Target not found: ${targetSelector}` };

  const sourceRect = source.getBoundingClientRect();
  const targetRect = target.getBoundingClientRect();

  const dataTransfer = new DataTransfer();

  source.dispatchEvent(new DragEvent('dragstart', {
    bubbles: true, cancelable: true, dataTransfer,
    clientX: sourceRect.left + sourceRect.width / 2,
    clientY: sourceRect.top + sourceRect.height / 2,
  }));

  target.dispatchEvent(new DragEvent('dragover', {
    bubbles: true, cancelable: true, dataTransfer,
    clientX: targetRect.left + targetRect.width / 2,
    clientY: targetRect.top + targetRect.height / 2,
  }));

  target.dispatchEvent(new DragEvent('drop', {
    bubbles: true, cancelable: true, dataTransfer,
    clientX: targetRect.left + targetRect.width / 2,
    clientY: targetRect.top + targetRect.height / 2,
  }));

  source.dispatchEvent(new DragEvent('dragend', {
    bubbles: true, cancelable: true, dataTransfer,
  }));

  return { success: true };
}

function waitForElement(selector, text, timeoutMs) {
  return new Promise((resolve) => {
    const startTime = Date.now();

    function check() {
      if (selector) {
        const el = document.querySelector(selector);
        if (el) {
          if (text) {
            if (el.textContent?.includes(text)) {
              return resolve({ found: true, selector, elapsed: Date.now() - startTime });
            }
          } else {
            return resolve({ found: true, selector, tag: el.tagName, elapsed: Date.now() - startTime });
          }
        }
      } else if (text) {
        if (document.body.textContent?.includes(text)) {
          return resolve({ found: true, text, elapsed: Date.now() - startTime });
        }
      }

      if (Date.now() - startTime >= timeoutMs) {
        return resolve({ found: false, timeout: true, elapsed: timeoutMs });
      }

      setTimeout(check, 200);
    }

    check();
  });
}

function highlightElementInPage(selector, color, duration) {
  const el = document.querySelector(selector);
  if (!el) return { success: false, error: `Element not found: ${selector}` };

  const originalOutline = el.style.outline;
  const originalBg = el.style.backgroundColor;
  const originalTransition = el.style.transition;

  el.style.transition = 'outline 0.2s, background-color 0.2s';
  el.style.outline = `3px solid ${color.replace('0.3', '0.8')}`;
  el.style.backgroundColor = color;
  el.scrollIntoView({ behavior: 'smooth', block: 'center' });

  setTimeout(() => {
    el.style.outline = originalOutline;
    el.style.backgroundColor = originalBg;
    el.style.transition = originalTransition;
  }, duration);

  return { success: true, selector, tag: el.tagName };
}

function getStorage(storageType, key) {
  const storage = storageType === 'session' ? sessionStorage : localStorage;

  if (key) {
    const value = storage.getItem(key);
    try {
      return { key, value: JSON.parse(value) };
    } catch {
      return { key, value };
    }
  }

  // Return all entries (up to 100)
  const entries = {};
  const maxEntries = Math.min(storage.length, 100);
  for (let i = 0; i < maxEntries; i++) {
    const k = storage.key(i);
    const v = storage.getItem(k);
    try { entries[k] = JSON.parse(v); } catch { entries[k] = v; }
  }
  return { storageType, entries, count: storage.length };
}

function setStorage(storageType, key, value) {
  const storage = storageType === 'session' ? sessionStorage : localStorage;
  if (value === null || value === undefined) {
    storage.removeItem(key);
    return { success: true, action: 'removed', key };
  }
  storage.setItem(key, typeof value === 'string' ? value : JSON.stringify(value));
  return { success: true, action: 'set', key };
}

function getConsoleLogs(level, clear) {
  // Install console interceptor if not present
  if (!window.__assistantConsoleBuffer) {
    window.__assistantConsoleBuffer = [];
    const origLog = console.log;
    const origWarn = console.warn;
    const origError = console.error;
    const origInfo = console.info;

    const capture = (lvl, origFn) => (...args) => {
      if (window.__assistantConsoleBuffer.length < 200) {
        window.__assistantConsoleBuffer.push({
          level: lvl,
          message: args.map(a => {
            try { return typeof a === 'object' ? JSON.stringify(a) : String(a); }
            catch { return String(a); }
          }).join(' '),
          timestamp: Date.now(),
        });
      }
      origFn.apply(console, args);
    };

    console.log = capture('log', origLog);
    console.warn = capture('warn', origWarn);
    console.error = capture('error', origError);
    console.info = capture('info', origInfo);
  }

  let logs = window.__assistantConsoleBuffer || [];
  if (level) {
    logs = logs.filter(l => l.level === level);
  }

  const result = { logs: logs.slice(-100), total: logs.length };

  if (clear) {
    window.__assistantConsoleBuffer = [];
  }

  return result;
}

function getNetworkRequests(filter, clear) {
  // Install performance observer if not present
  if (!window.__assistantNetworkBuffer) {
    window.__assistantNetworkBuffer = [];

    // Use PerformanceObserver for Resource Timing
    try {
      const observer = new PerformanceObserver((list) => {
        for (const entry of list.getEntries()) {
          if (window.__assistantNetworkBuffer.length < 500) {
            window.__assistantNetworkBuffer.push({
              name: entry.name,
              type: entry.initiatorType,
              duration: Math.round(entry.duration),
              size: entry.transferSize || 0,
              startTime: Math.round(entry.startTime),
            });
          }
        }
      });
      observer.observe({ type: 'resource', buffered: true });
      window.__assistantNetworkObserver = observer;
    } catch { /* PerformanceObserver not supported */ }
  }

  let requests = window.__assistantNetworkBuffer || [];
  if (filter) {
    const f = filter.toLowerCase();
    requests = requests.filter(r =>
      r.name.toLowerCase().includes(f) ||
      r.type.toLowerCase().includes(f)
    );
  }

  const result = { requests: requests.slice(-200), total: requests.length };

  if (clear) {
    window.__assistantNetworkBuffer = [];
  }

  return result;
}

function setupDialogHandler(action, promptText) {
  // Set up a handler for the next dialog (alert/confirm/prompt)
  window.__assistantDialogResult = null;

  const handler = (event) => {
    window.__assistantDialogResult = {
      type: event.type === 'beforeunload' ? 'beforeunload' : 'dialog',
      message: event.message || event.returnValue,
      defaultPrompt: event.defaultValue,
    };

    if (action === 'dismiss') {
      event.preventDefault();
      event.returnValue = '';
      return false;
    }
    // accept is the default behavior
  };

  // Override window methods for next dialog
  const origAlert = window.alert;
  const origConfirm = window.confirm;
  const origPrompt = window.prompt;

  window.alert = (msg) => {
    window.__assistantDialogResult = { type: 'alert', message: msg };
    window.alert = origAlert;
    // Silently accept
  };

  window.confirm = (msg) => {
    window.__assistantDialogResult = { type: 'confirm', message: msg };
    window.confirm = origConfirm;
    return action === 'accept';
  };

  window.prompt = (msg, defaultValue) => {
    window.__assistantDialogResult = { type: 'prompt', message: msg, defaultValue };
    window.prompt = origPrompt;
    if (action === 'dismiss') return null;
    return promptText !== null ? promptText : defaultValue;
  };

  // Auto-restore after 30 seconds
  setTimeout(() => {
    window.alert = origAlert;
    window.confirm = origConfirm;
    window.prompt = origPrompt;
  }, 30000);

  return { success: true, action, message: 'Dialog handler installed for next dialog' };
}

// ── Badge & Status ─────────────────────────────────────────────────

function updateBadge(text, color) {
  chrome.action.setBadgeText({ text });
  chrome.action.setBadgeBackgroundColor({ color });
}

function broadcastStatus(status) {
  chrome.runtime.sendMessage({ type: 'status', ...status }).catch(() => {});
}

// ── Message Listener (from popup) ──────────────────────────────────

chrome.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  if (msg.type === 'get_status') {
    sendResponse({ connected, backendUrl });
    return;
  }
  if (msg.type === 'connect') {
    connect().then(() => sendResponse({ ok: true })).catch(e => sendResponse({ error: e.message }));
    return true; // async
  }
  if (msg.type === 'pick_element') {
    void pickForChat();
    sendResponse({ ok: true });
    return;
  }
  if (msg.type === 'disconnect') {
    disconnect();
    sendResponse({ ok: true });
    return;
  }
  if (msg.type === 'save_settings') {
    chrome.storage.local.set({
      apiKey: msg.apiKey,
      backendUrl: msg.backendUrl || DEFAULT_BACKEND_URL,
    }).then(() => {
      loadSettings().then(() => sendResponse({ ok: true }));
    });
    return true; // async
  }
});

// ── Tab Change Notifications ───────────────────────────────────────

chrome.tabs.onUpdated.addListener((tabId, changeInfo, tab) => {
  if (connected && ws && changeInfo.status === 'complete') {
    ws.send(JSON.stringify({
      type: 'tab_update',
      tab: { id: tabId, url: tab.url, title: tab.title },
    }));
  }
});

// ── Auto-Connect on Startup ────────────────────────────────────────

loadSettings().then((data) => {
  if (data.apiKey) {
    connect();
  } else {
    updateBadge('!', '#FF0000');
  }
});

// Read-only monitor probe: navigation/login and missing elements are failures, not completion.
async function cmdObserve({ tabId, url, selector }) {
  if (!Number.isInteger(tabId) || !url || !selector) throw new Error('Monitor requires tabId, url and selector');
  const tab = await getTargetTab({ tabId });
  const results = await runScript(tab, (expectedUrl, css) => {
    if (location.href !== expectedUrl) return { error: 'Monitored tab changed URL or requires login' };
    const element = document.querySelector(css);
    if (!element) return { error: 'Monitored status element is missing' };
    return { url: location.href, text: (element.textContent || '').trim().slice(0, 8000) };
  }, [url, selector]);
  if (!results?.[0]?.result) throw new Error('Monitor observation unavailable');
  return results[0].result;
}

async function cmdFillLogin({tabId,workspaceId=null,origin,username,password,usernameSelector,passwordSelector}) {
  try {
    if(!Number.isInteger(tabId))throw new Error();
    const state=await chrome.storage.local.get(['octipusLoginUnsafe','octipusLoginProtected','octipusLoginWorkspaceId']);
    if(state.octipusLoginUnsafe||(state.octipusLoginProtected&&state.octipusLoginWorkspaceId!==workspaceId))throw new Error();
    const tab=await getTargetTab({tabId});
    if(new URL(tab.url).origin!==origin)throw new Error();
    await chrome.storage.local.set({octipusLoginProtected:true,octipusLoginWorkspaceId:workspaceId});
    const results=await runScript(tab,fillSavedLogin,[{origin,username,password,usernameSelector,passwordSelector}]);
    if(results.length!==1||results[0].result!==true)throw new Error();
    return {filled:true};
  }catch{throw new Error('Login fill refused: check domain and visible same-origin login fields');}
}
function fillSavedLogin(input) {
  if(location.origin!==input.origin)return false;
  const users=document.querySelectorAll(input.usernameSelector);
  const passwords=document.querySelectorAll(input.passwordSelector);
  if(users.length!==1||passwords.length!==1)return false;
  const user=users[0],password=passwords[0];
  if(!(user instanceof HTMLInputElement)||!(password instanceof HTMLInputElement)||user===password)return false;
  if(!['text','email','tel'].includes(user.type)||password.type!=='password')return false;
  if([user,password].some(el=>el.disabled||el.readOnly||!el.getClientRects().length))return false;
  if(user.form!==password.form)return false;
  if(user.form&&new URL(user.form.action,location.href).origin!==input.origin)return false;
  const setter=Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value')?.set;
  if(!setter)return false;
  setter.call(user,input.username);setter.call(password,input.password);
  for(const el of [user,password]){el.dispatchEvent(new Event('input',{bubbles:true}));el.dispatchEvent(new Event('change',{bubbles:true}));}
  return true;
}

/**
 * Outlines the element under the pointer until one is clicked (resolves with
 * its description) or Escape is pressed (resolves `null`). The click does not
 * reach the page.
 */
function pickElementInPage() {
  return new Promise((resolve) => {
    const box = document.createElement('div');
    box.setAttribute('data-octipus-picker', '');
    box.style.cssText = 'position:fixed;z-index:2147483647;pointer-events:none;border:2px solid #4285f4;background:rgba(66,133,244,.2);box-sizing:border-box;top:0;left:0;width:0;height:0';
    document.documentElement.appendChild(box);

    const selectorOf = (element) => {
      const parts = [];
      for (let node = element; node && node.nodeType === 1; node = node.parentElement) {
        if (node.id) {
          const byId = `#${CSS.escape(node.id)}`;
          if (document.querySelectorAll(byId).length === 1) { parts.unshift(byId); break; }
        }
        const tag = node.localName;
        const twins = node.parentElement ? [...node.parentElement.children].filter(n => n.localName === tag) : [];
        parts.unshift(twins.length > 1 ? `${tag}:nth-of-type(${twins.indexOf(node) + 1})` : tag);
      }
      return parts.join(' > ');
    };

    const htmlOf = (element) => {
      const copy = element.cloneNode(true);
      const all = [copy, ...copy.querySelectorAll('*')];
      for (const node of all) {
        if (node.localName === 'script') { node.textContent = ''; continue; }
        // What a password or hidden field holds stays on the page.
        if (node.localName === 'input' && ['password', 'hidden'].includes((node.getAttribute('type') || '').toLowerCase())) {
          node.removeAttribute('value');
        }
      }
      return copy.outerHTML.slice(0, 12000);
    };

    const stylesOf = (element) => {
      const computed = getComputedStyle(element);
      const idle = ['', 'none', 'normal', 'auto', '0px', 'visible', 'static', 'rgba(0, 0, 0, 0)'];
      return ['display', 'position', 'width', 'height', 'margin', 'padding', 'border', 'border-radius', 'color',
        'background-color', 'background-image', 'font-family', 'font-size', 'font-weight', 'line-height',
        'text-align', 'flex-direction', 'justify-content', 'align-items', 'gap', 'grid-template-columns',
        'box-shadow', 'opacity', 'z-index', 'overflow']
        .map(name => [name, computed.getPropertyValue(name)])
        .filter(([, value]) => !idle.includes(value) && !value.startsWith('0px none'))
        .map(([name, value]) => `${name}: ${value.slice(0, 200)};`)
        .join('\n');
    };

    const outline = (event) => {
      const rect = event.target.getBoundingClientRect();
      box.style.top = `${rect.top}px`;
      box.style.left = `${rect.left}px`;
      box.style.width = `${rect.width}px`;
      box.style.height = `${rect.height}px`;
    };
    const swallow = (event) => {
      event.preventDefault();
      event.stopImmediatePropagation();
    };
    const done = (result) => {
      window.removeEventListener('mousemove', outline, true);
      window.removeEventListener('click', choose, true);
      window.removeEventListener('keydown', cancel, true);
      for (const type of blocked) window.removeEventListener(type, swallow, true);
      box.remove();
      // Two frames, so the outline is not in the screenshot.
      requestAnimationFrame(() => requestAnimationFrame(() => resolve(result)));
    };
    const choose = (event) => {
      swallow(event);
      const element = event.target;
      const rect = element.getBoundingClientRect();
      done({
        url: location.href,
        title: document.title,
        selector: selectorOf(element),
        html: htmlOf(element),
        styles: stylesOf(element),
        rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
        scale: window.devicePixelRatio || 1,
      });
    };
    const cancel = (event) => {
      if (event.key !== 'Escape') return;
      swallow(event);
      done(null);
    };
    const blocked = ['mousedown', 'mouseup', 'pointerdown', 'pointerup', 'dblclick', 'auxclick', 'contextmenu'];
    window.addEventListener('mousemove', outline, true);
    window.addEventListener('click', choose, true);
    window.addEventListener('keydown', cancel, true);
    for (const type of blocked) window.addEventListener(type, swallow, true);
  });
}
