/**
 * MCP Apps (SEP-1865): the `ui://` page a tool comes with, shown under the
 * answer. The page is the server's code, so it runs as an interactive answer
 * does: in an opaque-origin frame inside a frame of ours, with no network.
 *
 *   chat page ─ iframe HOST (our code) ─ iframe APP (the server's page)
 *
 * The specification asks a web host for a proxy on a second origin with
 * `allow-same-origin`; an opaque origin separates more, at the price that a
 * page cannot use `localStorage` or cookies.
 */
import { jsonForScript } from '../html';
import { cleanSuggestedText, isSafeInlineUiLink } from '../inline-ui/bridge';
import { INLINE_UI_WITHHELD_GLOBALS } from '../inline-ui/frames';

export const MCP_APP_PROTOCOL = '2026-01-26';
export const MCP_APP_SANDBOX = 'allow-scripts allow-forms';
const MAX_MESSAGE_CHARS = 64 * 1024;
const MESSAGES_PER_SECOND = 100;

/** One call of a tool with a page, as the answer row keeps it (`metadata.mcpApps`). */
export interface McpAppCall {
  id: string;
  serverId: string;
  tool: string;
  /** Both are left out when the call is too large to keep. */
  input?: Record<string, unknown>;
  result?: Record<string, unknown>;
}

const isObject = (v: unknown): v is Record<string, unknown> => !!v && typeof v === 'object' && !Array.isArray(v);

/** The app calls of an answer (`metadata.mcpApps`, or a live reply's `apps`). */
export function mcpAppsFrom(value: unknown): McpAppCall[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const apps = value.flatMap((raw): McpAppCall[] => {
    if (!isObject(raw) || typeof raw.id !== 'string' || typeof raw.serverId !== 'string' || typeof raw.tool !== 'string') return [];
    return [{
      id: raw.id,
      serverId: raw.serverId,
      tool: raw.tool,
      ...(isObject(raw.input) && { input: raw.input }),
      ...(isObject(raw.result) && { result: raw.result }),
    }];
  });
  return apps.length ? apps : undefined;
}

/** No network, no frames, no form posts; scripts and styles only as written into the page. */
const APP_CSP = [
  "default-src 'none'",
  "script-src 'unsafe-inline'",
  "style-src 'unsafe-inline'",
  'img-src data: blob:',
  'font-src data:',
  'media-src data: blob:',
  "connect-src 'none'",
  "frame-src 'none'",
  "child-src 'none'",
  "worker-src 'none'",
  "manifest-src 'none'",
  "form-action 'none'",
  "base-uri 'none'",
].join('; ');

const GUARDS = `<meta http-equiv="Content-Security-Policy" content="${APP_CSP}"><meta name="referrer" content="no-referrer"><meta http-equiv="x-dns-prefetch-control" content="off">`;

// WebRTC is outside CSP. A page can still reach it through a frame it writes
// itself; what it could send is what its own server already gave it.
const PRELUDE = `(function(){${jsonForScript(INLINE_UI_WITHHELD_GLOBALS)}.forEach(function(n){try{Object.defineProperty(window,n,{value:undefined,writable:false,configurable:false})}catch(e){}});document.currentScript.remove()})();`;

/** The server's page with the guards in front of it, whatever it starts with. */
export function buildAppPage(html: string): string {
  return `<!doctype html><meta charset="utf-8">${GUARDS}<script>${PRELUDE}</script>${html}`;
}

const HOST_RUNTIME = String.raw`(function (H) {
  'use strict';
  var w = window, d = document, parentRef = w.parent;
  function send(type, data) {
    var m = { v: 1, ch: H.ch, src: 'octi-app-host', type: type };
    if (data) for (var k in data) m[k] = data[k];
    parentRef.postMessage(m, '*');
  }
  var f = d.createElement('iframe');
  f.setAttribute('sandbox', H.sandbox);
  f.setAttribute('referrerpolicy', 'no-referrer');
  f.setAttribute('title', H.title);
  f.style.cssText = 'border:0;width:100%;height:100%;display:block';
  var loads = 0, stopped = false, recent = [];
  function stop(reason) {
    if (stopped) return;
    stopped = true;
    if (f.parentNode) f.parentNode.removeChild(f);
    send('stopped', { reason: reason });
  }
  f.addEventListener('load', function () { loads++; if (loads > 1) stop('navigation'); });
  d.addEventListener('securitypolicyviolation', function () { stop('navigation'); });
  w.addEventListener('message', function (e) {
    if (stopped) return;
    var m = e.data;
    if (e.source === parentRef) {
      if (m && m.v === 1 && m.ch === H.ch && m.type === 'rpc' && f.contentWindow) f.contentWindow.postMessage(m.message, '*');
      return;
    }
    if (e.source !== f.contentWindow) return;
    var now = Date.now();
    recent.push(now);
    while (recent.length && now - recent[0] > 1000) recent.shift();
    if (recent.length > H.perSecond) { stop('flood'); return; }
    if (!m || typeof m !== 'object' || m.jsonrpc !== '2.0') return;
    var text;
    try { text = JSON.stringify(m); } catch (err) { return; }
    if (text.length <= H.maxChars) send('rpc', { message: JSON.parse(text) });
  });
  f.srcdoc = H.doc;
  d.body.appendChild(f);
})`;

/** The `srcdoc` of the frame the chat page creates. */
export function buildAppHostDocument(input: { channel: string; title: string; html: string }): string {
  const payload = {
    ch: input.channel,
    title: input.title,
    sandbox: MCP_APP_SANDBOX,
    perSecond: MESSAGES_PER_SECOND,
    maxChars: MAX_MESSAGE_CHARS,
    doc: buildAppPage(input.html),
  };
  // The app frame inherits this policy, so it allows what the app's does.
  return `<!doctype html><html><head>${GUARDS}<style>html,body{margin:0;padding:0;height:100%;overflow:hidden}</style></head>`
    + `<body><script>${HOST_RUNTIME}(${jsonForScript(payload)});</script></body></html>`;
}

/** What the chat page must do for one message of an app. */
export interface McpAppStep {
  /** Messages to post back to the app, in order. */
  send: object[];
  height?: number;
  /** Ask the person before doing it; answer the request with [`appAnswer`]. */
  ask?: { id: number | string; link: string } | { id: number | string; message: string };
  /** For the app's own server, through the backend's permission check. */
  call?: { id: number | string; method: 'tools/call' | 'resources/read'; params: Record<string, unknown> };
}

export interface McpAppHostInfo {
  call: McpAppCall;
  theme: 'light' | 'dark';
  locale: string;
  timeZone: string;
}

export const appAnswer = (id: number | string, ok: boolean, message = 'Refused'): object =>
  ok ? { jsonrpc: '2.0', id, result: {} } : { jsonrpc: '2.0', id, error: { code: -32000, message } };

const notify = (method: string, params: object): object => ({ jsonrpc: '2.0', method, params });

/** The host's side of the protocol for one message of the app. */
export function appStep(data: unknown, info: McpAppHostInfo): McpAppStep {
  const none: McpAppStep = { send: [] };
  if (!isObject(data) || data.jsonrpc !== '2.0' || typeof data.method !== 'string') return none;
  const params = isObject(data.params) ? data.params : {};
  const id = typeof data.id === 'number' || typeof data.id === 'string' ? data.id : null;
  if (id === null) {
    if (data.method === 'ui/notifications/initialized') {
      const { call } = info;
      return {
        send: [
          notify('ui/notifications/tool-input', { arguments: call.input ?? {} }),
          call.result
            ? notify('ui/notifications/tool-result', call.result)
            : notify('ui/notifications/tool-cancelled', { reason: 'The result was too large to keep.' }),
        ],
      };
    }
    if (data.method === 'ui/notifications/size-changed' && typeof params.height === 'number' && Number.isFinite(params.height)) {
      return { send: [], height: Math.ceil(params.height) };
    }
    return none;
  }
  const reply = (result: object): McpAppStep => ({ send: [{ jsonrpc: '2.0', id, result }] });
  const refuse = (message: string, code = -32000): McpAppStep => ({ send: [{ jsonrpc: '2.0', id, error: { code, message } }] });
  switch (data.method) {
    case 'ui/initialize':
      return reply({
        protocolVersion: MCP_APP_PROTOCOL,
        hostInfo: { name: 'Octipus', version: '1' },
        hostCapabilities: { openLinks: {}, serverTools: {}, serverResources: {} },
        hostContext: {
          theme: info.theme,
          locale: info.locale,
          timeZone: info.timeZone,
          platform: 'web',
          displayMode: 'inline',
          availableDisplayModes: ['inline'],
          toolInfo: { tool: { name: info.call.tool, inputSchema: { type: 'object' } } },
        },
      });
    case 'ping':
      return reply({});
    case 'ui/request-display-mode':
      return reply({ mode: 'inline' });
    case 'tools/call':
      return typeof params.name === 'string' && params.name
        ? { send: [], call: { id, method: data.method, params: { name: params.name, arguments: isObject(params.arguments) ? params.arguments : {} } } }
        : refuse('The call names no tool.', -32602);
    case 'resources/read':
      return typeof params.uri === 'string' && params.uri
        ? { send: [], call: { id, method: data.method, params: { uri: params.uri } } }
        : refuse('The read names no resource.', -32602);
    case 'ui/open-link':
      return typeof params.url === 'string' && isSafeInlineUiLink(params.url)
        ? { send: [], ask: { id, link: params.url } }
        : refuse('Only https links can be opened.');
    case 'ui/message': {
      const content = Array.isArray(params.content) ? params.content : [params.content];
      const message = cleanSuggestedText(content.map((c) => (isObject(c) && typeof c.text === 'string' ? c.text : '')).join('\n'));
      return message ? { send: [], ask: { id, message } } : refuse('The message has no text.', -32602);
    }
    default:
      return refuse('Method not found', -32601);
  }
}
