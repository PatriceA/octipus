/**
 * Black-box recording at the client edge: `globalThis.fetch` and
 * `globalThis.WebSocket` are wrapped so every scenario — including the
 * unchanged suites from scripts/e2e — is recorded without touching its code.
 * Only traffic to the backend under test is recorded.
 */

export interface HttpPair {
  method: string;
  path: string;
  request: unknown;
  status: number;
  contentType: string;
  response: unknown;
}

export interface WsStream {
  path: string;
  frames: Array<{ dir: 'out' | 'in' | 'close'; data: unknown }>;
}

/** One MCP tool call of the `mcp-tools` scenario and what the MCP server answered. */
export interface McpCall { tool: string; args: unknown; isError?: boolean; content?: unknown[]; protocolError?: string }

export interface Recording { http: HttpPair[]; ws: WsStream[]; mcp: McpCall[] }

const parse = (text: string): unknown => {
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
};

let current: Recording | null = null;

/** Start a new recording; returns it (filled while scenarios run). */
export function beginRecording(): Recording {
  current = { http: [], ws: [], mcp: [] };
  return current;
}

export function endRecording(): void {
  current = null;
}

/**
 * Run `fn` with recording paused, for traffic whose count is not deterministic
 * (polling until another process has reacted). Not for `concurrent` scenarios:
 * their sibling requests made meanwhile would go unrecorded too.
 */
export async function unrecorded<T>(fn: () => Promise<T>): Promise<T> {
  const paused = current;
  current = null;
  try {
    return await fn();
  } finally {
    current = paused;
  }
}

/** Record an MCP tool call into the current recording (none: dropped). */
export function recordMcp(call: McpCall): void {
  current?.mcp.push(call);
}

let realFetch: typeof fetch = globalThis.fetch;

/** `fetch` that is never recorded, for traffic of another process whose count is timing (the MCP module refresh). */
export const unrecordedFetch: typeof fetch = (input, init) => realFetch(input, init);

export function installRecorder(backendOrigin: string): void {
  realFetch = globalThis.fetch;
  globalThis.fetch = async (input: string | URL | Request, init?: RequestInit): Promise<Response> => {
    const url = new URL(typeof input === 'string' || input instanceof URL ? String(input) : input.url);
    const response = await realFetch(input, init);
    if (!current || url.origin !== backendOrigin) return response;
    const rec = current;
    const method = (init?.method ?? (input instanceof Request ? input.method : 'GET')).toUpperCase();
    const body = typeof init?.body === 'string' ? parse(init.body) : init?.body ? '<binary>' : null;
    const text = await response.clone().text();
    rec.http.push({
      method,
      path: url.pathname + url.search,
      request: body,
      status: response.status,
      contentType: (response.headers.get('content-type') ?? '').split(';')[0],
      response: parse(text),
    });
    return response;
  };

  const RealWS = globalThis.WebSocket;
  class RecordingWebSocket extends RealWS {
    constructor(url: string | URL, protocols?: string | string[]) {
      super(url, protocols);
      const u = new URL(String(url));
      if (!current || u.host !== new URL(backendOrigin).host) return;
      const stream: WsStream = { path: u.pathname, frames: [] };
      current.ws.push(stream);
      this.addEventListener('message', (ev) => stream.frames.push({ dir: 'in', data: typeof ev.data === 'string' ? parse(ev.data) : '<binary>' }));
      this.addEventListener('close', (ev) => stream.frames.push({ dir: 'close', data: { code: ev.code } }));
      const send = this.send.bind(this);
      this.send = (data) => {
        stream.frames.push({ dir: 'out', data: typeof data === 'string' ? parse(data) : '<binary>' });
        send(data);
      };
    }
  }
  globalThis.WebSocket = RecordingWebSocket as typeof WebSocket;
}
