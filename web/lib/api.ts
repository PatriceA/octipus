import { rememberProblem } from './problem-report';
import { getDesktopApiUrl, getDesktopWsBase, isDesktop } from './tauri-backend';

const API_PORT = process.env.NEXT_PUBLIC_API_PORT || '3005';

/**
 * Get the API URL. Resolution order:
 *   1. Tauri desktop: the user-chosen backend base URL (resolved at runtime —
 *      see tauri-backend.ts). There is no same-origin proxy in the packaged app.
 *   2. NEXT_PUBLIC_API_URL env var (explicit full URL, build-time)
 *   3. Same-origin /api proxy (works in Docker and reverse-proxy setups)
 *   4. Auto-detect from browser hostname + API_PORT (direct access, LAN-friendly)
 *
 * The Next.js rewrite in next.config.mjs proxies /api/* to the backend,
 * so browser requests stay on the same origin — no cross-port issues.
 */
export function getApiUrl(): string {
  // Desktop (Tauri) talks directly to the chosen backend base URL.
  // DesktopConnectionGate resolves it before any request, so it is cached.
  if (isDesktop()) {
    const desktopUrl = getDesktopApiUrl();
    if (desktopUrl) return desktopUrl;
  }
  // Explicit env override takes priority
  if (process.env.NEXT_PUBLIC_API_URL) {
    return process.env.NEXT_PUBLIC_API_URL;
  }
  // In browser: use same-origin proxy (Next.js rewrites handle routing)
  if (typeof window !== 'undefined') {
    return '/api';
  }
  // SSR fallback (direct internal access)
  return `http://localhost:${API_PORT}/api`;
}

/**
 * HTTP methods we can safely re-send after a transient transport failure.
 *
 * The backend's Bun/Elysia HTTP listener can briefly drop and self-heal (see the
 * watchdog in src/api/server.ts), leaving a ~sub-second window where a request
 * either never connects or — worse — IS processed server-side but its response
 * is lost (the "Topics save: backend applied it, frontend showed 'Request
 * failed'" bug). Re-sending only makes sense for idempotent operations, where
 * replaying the same call reaches the same end state:
 *   - GET / HEAD / DELETE / PUT — idempotent by HTTP semantics.
 *   - PATCH — every PATCH endpoint in this app is a full-state field setter /
 *     upsert (topic config, model fields, skill fields), so replay is safe here.
 * POST is intentionally excluded — it creates, so a lost response must surface
 * rather than risk a duplicate.
 */
const RETRYABLE_METHODS = new Set(['GET', 'HEAD', 'PUT', 'DELETE', 'PATCH']);
/** Gateway statuses the Next proxy returns while the backend listener rebinds. */
const TRANSIENT_STATUSES = new Set([502, 503, 504]);
const MAX_TRANSIENT_RETRIES = 3;
/** Backoff per retry attempt (ms) — totals ~2.1s, outlasting a ~1s rebind. */
const RETRY_BACKOFF_MS = [300, 600, 1200];

const delay = (ms: number) => new Promise((r) => setTimeout(r, ms));

/** Window event: the server refused the selected workspace (`code: 'workspace_denied'`). */
export const WORKSPACE_DENIED_EVENT = 'workspace:denied';
export interface WorkspaceDeniedDetail {
  /** The workspace header the refused request carried. */
  workspaceId: string;
  /** The user deleted it; `deleting`: it can still come back. */
  deletion?: 'deleting' | 'deleted';
}

export class ApiError extends Error {
  /**
   * `body` is the parsed error response, for callers that act on more than the
   * message (the login page reads `requiresTOTP` from a 401).
   */
  constructor(
    message: string,
    readonly status: number,
    readonly retryAfterMs = 0,
    readonly body: Record<string, unknown> = {},
  ) {
    super(message);
    this.name = 'ApiError';
  }
}

/**
 * For `retry` of a query that shows other failures at once: read again when the
 * sign-in or the workspace became known during the read, as while a page loads.
 */
export const retryNewScope = (failures: number, error: Error): boolean =>
  failures < 3 && error instanceof ApiError && error.body.code === 'read_scope_changed';

export interface ReadOptions {
  /** Polling callers can surface the cooldown through their own status/retry UI. */
  retryRateLimit?: boolean;
  /** Never send it again by itself: without an answer the caller has to ask what happened. */
  once?: boolean;
}

class ApiClient {
  private token: string | null = null;
  /**
   * The workspace every request is scoped to (`X-Octipus-Workspace`, by id).
   * Set synchronously by `switchWorkspace`, before the query cache is
   * cleared, so no request leaves with the previous workspace's header.
   */
  private workspaceId: string | null = null;
  private defaultWorkspaceId: string | null = null;
  /**
   * The selection is a space on another install (federation §8.3): its id
   * names a pointer row here, not a workspace, so no request carries it as
   * `X-Octipus-Workspace` — the server would refuse the unknown workspace.
   * Its data goes through `/api/remote-spaces/:id/...`; every other request
   * runs in the default personal workspace.
   */
  private remote = false;
  private readPauseUntil = 0;

  setToken(token: string | null) {
    if (token !== this.token) { this.readPauseUntil = 0; this.defaultWorkspaceId = null; }
    this.token = token;
    if (token) {
      localStorage.setItem('auth_token', token);
    } else {
      localStorage.removeItem('auth_token');
    }
  }

  getToken(): string | null {
    if (this.token) return this.token;
    if (typeof window !== 'undefined') {
      this.token = localStorage.getItem('auth_token');
    }
    return this.token;
  }

  setWorkspaceId(id: string | null, kind: 'local' | 'remote' = 'local') {
    this.workspaceId = id;
    this.remote = kind === 'remote';
  }

  /** An omitted workspace header already means this default on the server. */
  setDefaultWorkspaceId(id: string | null) { this.defaultWorkspaceId = id; }

  private sameWorkspace(header: string | null, remoteSelection: string | null): boolean {
    if (remoteSelection !== (this.remote ? this.workspaceId : null)) return false;
    return (header ?? this.defaultWorkspaceId) === (this.workspaceHeader() ?? this.defaultWorkspaceId);
  }

  getWorkspaceId(): string | null {
    return this.workspaceId;
  }

  /** The header value: the selected workspace, never a space on another install. */
  private workspaceHeader(): string | null {
    return this.remote ? null : this.workspaceId;
  }

  private async request<T>(
    method: string,
    path: string,
    body?: unknown,
    readOptions: ReadOptions = {},
    extraHeaders: Record<string, string> = {},
    keepalive = false,
  ): Promise<T> {
    const headers: Record<string, string> = {
      ...extraHeaders,
      'Content-Type': 'application/json',
    };

    const token = this.getToken();
    if (token) {
      headers['Authorization'] = `Bearer ${token}`;
    }

    const workspace = this.workspaceHeader();
    const requestWorkspace = workspace ?? this.defaultWorkspaceId;
    const remoteSelection = this.remote ? this.workspaceId : null;
    if (workspace && !headers['X-Octipus-Workspace']) {
      headers['X-Octipus-Workspace'] = workspace;
    }

    const apiUrl = getApiUrl();
    // A redirect must never forward owner-entered vault fields to another server.
    const vaultDraft = method === 'POST' && /^\/chat\/approvals\/[^/]+\/secret$/.test(path);
    const retryable = !readOptions.once && RETRYABLE_METHODS.has(method);
    let rateRetries = 0;
    const readDeadline = Date.now() + 120_000;

    for (let attempt = 0; ; attempt++) {
      if (method === 'GET') {
        // Queue reads during the shared cooldown instead of failing page-load
        // effects which have no retry loop of their own. Mutations never replay.
        while (Date.now() < this.readPauseUntil) {
          if (readOptions.retryRateLimit === false || this.readPauseUntil > readDeadline) throw new ApiError('Automatic refresh is paused briefly.', 429, this.readPauseUntil - Date.now());
          await delay(Math.max(1, this.readPauseUntil - Date.now()) + Math.random() * 250);
        }
        if (token !== this.getToken() || !this.sameWorkspace(requestWorkspace, remoteSelection) || apiUrl !== getApiUrl()) throw new ApiError('The sign-in or workspace changed. Retry this read.', 409, 0, { code: 'read_scope_changed' });
      }
      let response: Response;
      try {
        response = await fetch(`${apiUrl}${path}`, {
          method,
          headers,
          body: body ? JSON.stringify(body) : undefined,
          credentials: 'include',
          ...(vaultDraft ? { redirect: 'error' as const } : {}),
          ...(keepalive ? { keepalive } : {}),
        });
      } catch (err) {
        // Network-level failure (connection refused/reset) — typically the
        // listener-drop window. Retry idempotent calls; otherwise surface it.
        if (retryable && attempt < MAX_TRANSIENT_RETRIES) {
          await delay(RETRY_BACKOFF_MS[attempt]);
          continue;
        }
        rememberProblem(`${method} ${path.split('?')[0]}: no answer from the server`);
        throw err instanceof Error ? err : new Error('Network request failed');
      }

      // The proxy returns 502/503/504 while the backend listener is rebinding.
      // For idempotent methods the call may have already committed (lost
      // response) or never ran — replaying reaches the same state either way.
      if (retryable && TRANSIENT_STATUSES.has(response.status) && attempt < MAX_TRANSIENT_RETRIES) {
        await delay(RETRY_BACKOFF_MS[attempt]);
        continue;
      }

      // A delayed read from a previous login, workspace or desktop backend
      // must neither replace current data nor expire the current login.
      if (method === 'GET' && (token !== this.getToken() || !this.sameWorkspace(requestWorkspace, remoteSelection) || apiUrl !== getApiUrl())) throw new ApiError('The sign-in or workspace changed. Retry this read.', 409, 0, { code: 'read_scope_changed' });
      if (!response.ok) {
        if (response.status === 401 && token === this.getToken() && apiUrl === getApiUrl()) {
          this.setToken(null);
          if (typeof window !== 'undefined') {
            window.dispatchEvent(new Event('auth:expired'));
          }
        }
        const error = await response.json().catch(() => ({ error: 'Request failed' }));
        this.checkDenied(response.status, error, headers);
        const retryHeader = response.headers.get('Retry-After');
        const seconds = Number(retryHeader ?? error.retryAfter);
        const retryAfterMs = response.status === 429
          ? (Number.isFinite(seconds) && seconds > 0 ? seconds * 1000
            : retryHeader && Number.isFinite(Date.parse(retryHeader)) ? Math.max(1000, Date.parse(retryHeader) - Date.now()) : 30_000)
          : 0;
        if (response.status === 429) {
          this.readPauseUntil = Math.max(this.readPauseUntil, Date.now() + retryAfterMs);
          if (method === 'GET' && readOptions.retryRateLimit !== false && rateRetries++ < 1 && this.readPauseUntil <= readDeadline) continue;
        }
        // Signing in again and waiting out a limit are not problems to report.
        if (!vaultDraft && response.status !== 401 && response.status !== 429) rememberProblem(`${method} ${path.split('?')[0]}: ${response.status} ${error.error || ''}`);
        throw new ApiError(error.error || `HTTP ${response.status}`, response.status, retryAfterMs, error);
      }

      return response.json();
    }
  }

  get<T>(path: string, options?: ReadOptions): Promise<T> {
    return this.request<T>('GET', path, undefined, options);
  }

  /** `headers`: such as `Idempotency-Key`, so the caller may safely send it again. */
  post<T>(path: string, body?: unknown, headers?: Record<string, string>): Promise<T> {
    return this.request<T>('POST', path, body, {}, headers);
  }

  put<T>(path: string, body?: unknown): Promise<T> {
    return this.request<T>('PUT', path, body);
  }

  patch<T>(path: string, body?: unknown): Promise<T> {
    return this.request<T>('PATCH', path, body);
  }

  /** A small change that is still sent when the page closes meanwhile. */
  patchOnLeaving<T>(path: string, body: unknown): Promise<T> {
    return this.request<T>('PATCH', path, body, {}, {}, true);
  }

  /** `body`: for the few DELETE routes that take one (a reason for the audit log). */
  delete<T>(path: string, body?: unknown, options?: Pick<ReadOptions, 'once'>): Promise<T> {
    return this.request<T>('DELETE', path, body, options);
  }

  /**
   * Auth headers only — no Content-Type. `fetch` must set that itself for
   * `FormData` so the multipart boundary is included; setting it by hand
   * produces a body the server cannot parse.
   */
  private authHeaders(): Record<string, string> {
    const headers: Record<string, string> = {};
    const token = this.getToken();
    if (token) headers.Authorization = `Bearer ${token}`;
    const workspace = this.workspaceHeader();
    if (workspace) headers['X-Octipus-Workspace'] = workspace;
    return headers;
  }

  /**
   * The selected workspace is gone, or a space the caller is no longer a
   * member of (the server answers every request so). The workspace context
   * switches to the default workspace and says why.
   */
  private checkDenied(status: number, error: Record<string, unknown>, headers: Record<string, string>): void {
    if (status !== 404 || error.code !== 'workspace_denied' || !headers['X-Octipus-Workspace'] || typeof window === 'undefined') return;
    window.dispatchEvent(new CustomEvent<WorkspaceDeniedDetail>(WORKSPACE_DENIED_EVENT, {
      detail: {
        workspaceId: headers['X-Octipus-Workspace'],
        deletion: error.deletion === 'deleting' || error.deletion === 'deleted' ? error.deletion : undefined,
      },
    }));
  }

  /** The JSON of a refusal, `{}` when it is none. */
  private async refusal(res: Response, headers: Record<string, string>): Promise<Record<string, unknown>> {
    const error = await res.json().catch(() => ({})) as Record<string, unknown>;
    this.checkDenied(res.status, error, headers);
    return error;
  }

  /** Multipart upload. Not routed through `request` — that JSON-encodes the body. */
  async upload<T>(path: string, files: File[], field = 'files'): Promise<T> {
    const form = new FormData();
    for (const file of files) form.append(field, file);
    const headers = this.authHeaders();
    const res = await fetch(`${getApiUrl()}${path}`, {
      method: 'POST',
      headers,
      body: form,
      credentials: 'include',
    });
    if (!res.ok) {
      const { error } = await this.refusal(res, headers);
      throw new Error(typeof error === 'string' ? error : `Upload failed (${res.status})`);
    }
    return res.json() as Promise<T>;
  }

  /**
   * POST JSON and read bytes back, with the answer's headers (synthesised
   * speech: `POST /voice/speak`). A refusal's JSON `error` is thrown as an
   * `ApiError`, like every other call.
   */
  async postForBlob(path: string, body: unknown): Promise<{ blob: Blob; headers: Headers }> {
    const headers = this.authHeaders();
    const res = await fetch(`${getApiUrl()}${path}`, {
      method: 'POST',
      headers: { ...headers, 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
      credentials: 'include',
    });
    if (!res.ok) {
      const error = await this.refusal(res, headers);
      throw new ApiError(typeof error.error === 'string' ? error.error : `HTTP ${res.status}`, res.status, 0, error);
    }
    return { blob: await res.blob(), headers: res.headers };
  }

  /**
   * Fetch binary content with the caller's credentials.
   *
   * Needed because an `<img src>` cannot carry them everywhere octipus runs:
   * in the browser the API is same-origin via the Next rewrite and the session
   * cookie rides along, but the Tauri desktop client talks to an arbitrary
   * remote base URL with a bearer token that a plain `<img>` never sends. One
   * authenticated fetch is correct in both, so we don't branch on deployment.
   */
  async getBlob(path: string): Promise<Blob> {
    return (await this.getBlobWithHeaders(path)).blob;
  }

  async getBlobWithHeaders(path: string, redirect?: RequestRedirect): Promise<{ blob: Blob; headers: Headers }> {
    const headers = this.authHeaders();
    const res = await fetch(`${getApiUrl()}${path}`, { headers, credentials: 'include', redirect });
    if (!res.ok) await this.refusal(res, headers);
    if (!res.ok) throw new Error(`Failed to load ${path} (${res.status})`);
    return { blob: await res.blob(), headers: res.headers };
  }
}

export const api = new ApiClient();

export function buildWsBase(): string {
  // Desktop (Tauri): WS goes straight to the chosen backend base URL.
  if (isDesktop()) {
    const desktopWs = getDesktopWsBase();
    if (desktopWs) return desktopWs;
  }
  if (process.env.NEXT_PUBLIC_API_URL) {
    return process.env.NEXT_PUBLIC_API_URL.replace(/^http/, 'ws').replace('/api', '');
  }
  if (typeof window !== 'undefined') {
    const { hostname } = window.location;
    const wsProtocol = window.location.protocol === 'https:' ? 'wss:' : 'ws:';
    return `${wsProtocol}//${hostname}:${API_PORT}`;
  }
  return `ws://localhost:${API_PORT}`;
}

/**
 * Get a token usable to sign a socket in: the gateway's `auth` frame
 * (`method: 'session_token'`), or the `/voice` handshake's `?token=`.
 *
 * Two paths:
 *   1. `localStorage.auth_token` — populated when the login response echoes
 *      a bearer token. This codebase uses HttpOnly cookies and does NOT
 *      echo, so this is almost always empty in the browser.
 *   2. `/api/auth/ws-ticket` — exchanges the HttpOnly cookie session for a
 *      short-lived bearer ticket. This is the path that lets WS work in
 *      the cookie-only setup. The fetch goes through Next.js's same-origin
 *      proxy so the cookie travels even though the WS itself is cross-origin.
 */
export async function getWsToken(): Promise<string | null> {
  const stored = api.getToken();
  if (stored) return stored;
  try {
    const res = await api.get<{ token?: string }>('/auth/ws-ticket');
    return res.token ?? null;
  } catch {
    return null;
  }
}

/**
 * Open a socket that signs in through its URL (`/voice`): a fresh ticket
 * when no long-lived bearer is stored in localStorage. The chat, permission
 * prompts and install progress use the shared gateway connection instead
 * (`lib/gateway.ts`).
 */
export async function createAuthenticatedWebSocket(
  path: string,
  query?: Record<string, string>,
): Promise<WebSocket> {
  const token = await getWsToken();
  // No ticket (session expired, or /auth/ws-ticket rate-limited) → do NOT open a
  // socket with an empty token. The backend rejects it instantly, and the
  // caller's reconnect loop would then hammer ws-ticket into a 429 storm that
  // never recovers. Throw so the caller backs off and retries instead.
  if (!token) throw new Error('No WebSocket auth ticket available');
  const params = new URLSearchParams({ token, ...(query ?? {}) });
  return new WebSocket(`${buildWsBase()}${path}?${params.toString()}`);
}
