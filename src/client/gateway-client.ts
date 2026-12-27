import { apiBaseFromGatewayUrl } from '@/client/cli-login';
import { clearCliSession, readCliSession } from '@/client/cli-session';
import type { ChatDeliveryMessage, ChatQueueResultMessage, ClientMessage, GatewayMessage, SendMode } from '@/shared/gateway-protocol';
import type { ChatAttachment } from '@/shared/chat-attachments';

const DEFAULT_GATEWAY_URL = 'ws://localhost:3007/gateway';

/** A session file a turn names (`chat.send` `fileRefs`). */
export interface FileRef { path: string; version?: string; protectionLevel?: import('@/shared/protection').ProtectionLevel }

/** One file stored by `POST /sessions/:id/attachments`. */
export interface UploadedAttachment { path: string; name: string }

/** How long `getJson` waits for a whole answer. */
export const GET_JSON_TIMEOUT_MS = 10_000;
/** The largest answer `getJson` reads; a bigger one is refused rather than held in memory. */
export const GET_JSON_MAX_BYTES = 5 * 1024 * 1024;

/** A response body as text, refused past `maxBytes` (by its length header, or while reading). */
async function readBounded(response: Response, maxBytes: number): Promise<string> {
  const tooLarge = () => new Error(`the answer is larger than ${Math.round(maxBytes / 1024)} KiB`);
  const declared = Number(response.headers.get('content-length'));
  if (Number.isFinite(declared) && declared > maxBytes) { await response.body?.cancel(); throw tooLarge(); }
  if (!response.body) return '';
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > maxBytes) { await reader.cancel(); throw tooLarge(); }
    chunks.push(value);
  }
  return Buffer.concat(chunks).toString('utf8');
}

/** An attachment's base64 bytes as a file for a multipart upload. */
function decodeAttachment(attachment: ChatAttachment): File {
  return new File([Buffer.from(attachment.data, 'base64')], attachment.name, { type: attachment.mimeType });
}

export type ConnectionStatus = 'disconnected' | 'connecting' | 'authenticating' | 'connected' | 'error';

/** The parts of a gateway `error` frame a client acts on. */
export interface GatewayErrorFrame { code: string; sessionId?: string; turnId?: string }

export interface GatewayClientOptions {
  url?: string;
  onEvent?: (event: any) => void;
  onCommandResult?: (name: string, result: unknown, error?: string, data?: unknown) => void;
  onStatusChange?: (status: ConnectionStatus) => void;
  /**
   * An error to show. `frame` is set for the gateway's `error` frames: its
   * code, and — when it answers a `chat.send` — that send's session and
   * `turnId`. Errors of this client itself (a dropped socket, a frame over
   * the size cap, dropped events) have none.
   */
  onError?: (error: string, frame?: GatewayErrorFrame) => void;
  /** What became of a `chat.send` (`chat.delivery`): steered, queued, restarted or refused. */
  onDelivery?: (delivery: ChatDeliveryMessage) => void;
  /** The answer to a `chat.queue.*` frame (steering v2, S6). */
  onQueueResult?: (result: ChatQueueResultMessage) => void;
  /**
   * Who this client is now acting as — null when signed out. Fires on every
   * connect and when a rejected login is cleared, so a status bar can't keep
   * showing a signed-in user whose session is already gone.
   */
  onIdentityChange?: (identity: { username: string; userId: string } | null) => void;
  /**
   * There is no usable CLI login: none stored, or the gateway rejected it.
   * The client does not connect until one is stored (`loginWithPassword`)
   * and `connect()` / `reauthenticate()` is called again. Without this
   * handler the condition is reported through `onError`.
   */
  onLoginRequired?: (reason: string) => void;
  /**
   * Phase 4 workspace propagation. When set, the connect URL gets
   * a `?workspace=<slug-or-uuid>` query parameter that the backend
   * gateway feeds into `resolveWorkspace`. The resolver maps the
   * value to a workspace owned by the principal; another user's or an
   * unknown one is refused. Re-evaluated
   * on every connect (including reconnects), so a runtime
   * workspace switch picks up after the next disconnect cycle.
   */
  getWorkspace?: () => string | null | undefined;
}

/**
 * Gateway WebSocket client for the TUI.
 * Connects to ws://localhost:PORT/gateway with the stored CLI login
 * (`~/.octipus/session.json`, written by `loginWithPassword`). There is no
 * machine account: a terminal acts as a signed-in user or not at all.
 */
export class GatewayClient {
  private ws: WebSocket | null = null;
  private status: ConnectionStatus = 'disconnected';
  private options: GatewayClientOptions;
  private reconnectTimer: NodeJS.Timeout | null = null;
  private reconnectAttempts = 0;
  private maxReconnectAttempts = 10;
  /** Who the last connect authenticated as, or null when signed out. */
  private authenticatedAs: { username: string; userId: string } | null = null;
  /** The server's frame cap from `auth_ok` (`gateway.maxFrameBytes`). */
  private maxFrameBytes: number | null = null;
  /**
   * The current socket got `auth_ok`. Read by `onclose` to decide on a
   * reconnect: the status cannot say, because a socket that dies abnormally
   * fires `error` (status 'error') before `close`.
   */
  private authenticated = false;

  constructor(options: GatewayClientOptions) {
    this.options = options;
  }

  /**
   * Connect to the gateway.
   */
  async connect(): Promise<void> {
    const baseUrl = this.options.url || DEFAULT_GATEWAY_URL;
    const ws = this.options.getWorkspace?.();
    const url = ws
      ? `${baseUrl}${baseUrl.includes('?') ? '&' : '?'}workspace=${encodeURIComponent(ws)}`
      : baseUrl;
    // The stored login is the only credential: it makes this terminal the
    // same principal as the browser (own memories, own vault secrets, own
    // settings, and only that user's sessions and events).
    const session = readCliSession();
    if (!session) {
      this.authenticatedAs = null;
      this.options.onIdentityChange?.(null);
      this.setStatus('disconnected');
      this.requireLogin('Not signed in');
      return;
    }
    const auth = { method: 'session_token' as const, credentials: { token: session.token } };
    this.authenticatedAs = { username: session.username, userId: session.userId };
    this.options.onIdentityChange?.(this.authenticatedAs);

    this.setStatus('connecting');

    try {
      this.ws = new WebSocket(url);

      this.ws.onopen = () => {
        this.setStatus('authenticating');
        this.send({
          type: 'auth',
          method: auth.method,
          credentials: auth.credentials,
          clientType: 'tui',
          clientVersion: '1.0.0',
        });
      };

      this.ws.onmessage = (event) => {
        this.handleMessage(event.data as string);
      };

      this.ws.onclose = (event) => {
        const wasConnected = this.authenticated;
        this.authenticated = false;
        this.setStatus('disconnected');
        if (wasConnected && event.code !== 1000) {
          this.scheduleReconnect();
        }
      };

      this.ws.onerror = () => {
        this.setStatus('error');
        this.options.onError?.('WebSocket connection error');
      };
    } catch (err) {
      this.setStatus('error');
      this.options.onError?.((err as Error).message);
    }
  }

  /**
   * Disconnect from the gateway.
   */
  disconnect(): void {
    if (this.reconnectTimer) {
      clearTimeout(this.reconnectTimer);
      this.reconnectTimer = null;
    }
    if (this.ws) {
      // Detach BEFORE closing. The old socket's `onclose` fires when the server
      // acks, which on a reconnect lands after the new socket is already up —
      // and it would stamp the live connection 'disconnected' with no retry
      // scheduled (code 1000). A stale `onmessage` would likewise still be
      // feeding this client.
      const stale = this.ws;
      stale.onopen = null;
      stale.onmessage = null;
      stale.onclose = null;
      stale.onerror = null;
      this.ws = null;
      this.authenticated = false;
      stale.close(1000, 'TUI exit');
    }
    this.setStatus('disconnected');
  }

  /** The signed-in user, or null when signed out. */
  getIdentity(): { username: string; userId: string } | null {
    return this.authenticatedAs;
  }

  /** Drop the connection and re-establish it, picking up a new stored login. */
  async reauthenticate(): Promise<void> {
    try { this.disconnect(); } catch { /* already down */ }
    await this.connect();
  }

  /**
   * Send a chat message. Files go up first with `uploadAttachments`; the
   * turn names them in `fileRefs`, so the frame carries no file bytes.
   * `mode` says what to do when a turn is running (`SEND_MODES`); the server
   * defaults to `auto`. `turnId` is echoed on what ends the turn. `replaces`
   * is the user's earlier message this one takes the place of.
   */
  sendChat(sessionId: string, content: string, projectPath?: string, fileRefs?: FileRef[], mode?: SendMode, turnId?: string, replaces?: string): boolean {
    const message: ClientMessage = {
      type: 'chat.send',
      sessionId,
      content,
      ...(projectPath ? { projectPath } : {}),
      ...(fileRefs?.length ? { fileRefs } : {}),
      ...(mode ? { mode } : {}),
      ...(turnId ? { turnId } : {}),
      ...(replaces ? { replaces } : {}),
    };
    // A frame over the server's cap would close the socket mid-send; say so
    // instead, with the setting that governs it.
    const size = Buffer.byteLength(JSON.stringify(message));
    if (this.maxFrameBytes !== null && size > this.maxFrameBytes) {
      this.options.onError?.(
        `Message not sent: it is ${Math.ceil(size / 1024)} KiB and the server accepts at most ${Math.floor(this.maxFrameBytes / 1024)} KiB per message (gateway.maxFrameBytes). Shorten it, or raise the setting.`,
      );
      return false;
    }
    return this.send(message);
  }

  /**
   * Upload files for the next turn over REST (`POST /sessions/:id/attachments`,
   * as the web does), so their size is bounded by the upload limit rather
   * than by the gateway's frame cap. A session the server has not seen yet
   * (the TUI picks its id before the first message) is created first, in
   * this client's workspace, and its id returned: the caller continues in it.
   * Throws with the server's reason when the upload fails.
   */
  async uploadAttachments(sessionId: string, attachments: ChatAttachment[], title: string): Promise<{ sessionId: string; uploaded: UploadedAttachment[] }> {
    const session = readCliSession();
    if (!session) throw new Error('Not signed in');
    const base = apiBaseFromGatewayUrl(this.options.url || DEFAULT_GATEWAY_URL);
    const workspace = this.options.getWorkspace?.();
    const headers: Record<string, string> = {
      Authorization: `Bearer ${session.token}`,
      ...(workspace ? { 'X-Octipus-Workspace': workspace } : {}),
    };
    const upload = async (id: string): Promise<Response> => {
      const form = new FormData();
      for (const attachment of attachments) form.append('files', decodeAttachment(attachment));
      return fetch(`${base}/sessions/${encodeURIComponent(id)}/attachments`, { method: 'POST', headers, body: form });
    };

    let target = sessionId;
    let response = await upload(target);
    if (response.status === 404) {
      const created = await fetch(`${base}/sessions`, {
        method: 'POST',
        headers: { ...headers, 'Content-Type': 'application/json' },
        body: JSON.stringify({ channelType: 'tui', channelId: `tui-${Date.now().toString(36)}`, title: title.slice(0, 100) || 'TUI conversation' }),
      });
      const body = (await created.json().catch(() => ({}))) as { id?: string; error?: string };
      if (!created.ok || !body.id) throw new Error(body.error || `Could not start a session (HTTP ${created.status})`);
      target = body.id;
      response = await upload(target);
    }
    const body = (await response.json().catch(() => ({}))) as { uploaded?: UploadedAttachment[]; error?: string };
    if (!response.ok || !body.uploaded) throw new Error(body.error || `Upload failed (HTTP ${response.status})`);
    return { sessionId: target, uploaded: body.uploaded };
  }

  /**
   * Read a REST resource as this client's user, in its workspace — the
   * routes the web reads (`/sessions/:id/messages`, `/roles`, `/skills`).
   * `path` is under the API base (`/api`). Throws with the server's reason
   * when the answer is not a success.
   */
  getJson<T>(path: string, limits: { timeoutMs?: number; maxBytes?: number } = {}): Promise<T> {
    return this.requestJson<T>(path, {}, limits);
  }

  /** `POST` a JSON body to a REST route, as `getJson` reads one. */
  postJson<T>(path: string, body: unknown): Promise<T> {
    return this.requestJson<T>(path, { method: 'POST', body: JSON.stringify(body), headers: { 'Content-Type': 'application/json' } });
  }

  private async requestJson<T>(path: string, init: { method?: string; body?: string; headers?: Record<string, string> }, limits: { timeoutMs?: number; maxBytes?: number } = {}): Promise<T> {
    const { timeoutMs = GET_JSON_TIMEOUT_MS, maxBytes = GET_JSON_MAX_BYTES } = limits;
    const session = readCliSession();
    if (!session) throw new Error('Not signed in');
    const base = apiBaseFromGatewayUrl(this.options.url || DEFAULT_GATEWAY_URL);
    const workspace = this.options.getWorkspace?.();
    let text: string;
    let response: Response;
    try {
      response = await fetch(`${base}${path}`, {
        ...init,
        headers: { ...init.headers, Authorization: `Bearer ${session.token}`, ...(workspace ? { 'X-Octipus-Workspace': workspace } : {}) },
        signal: AbortSignal.timeout(timeoutMs),
      });
      text = await readBounded(response, maxBytes);
    } catch (error) {
      if (error instanceof Error && error.name === 'TimeoutError') throw new Error(`no answer within ${Math.round(timeoutMs / 1000)} s`);
      throw error;
    }
    let body: (T & { error?: string }) | null = null;
    try { body = JSON.parse(text) as T & { error?: string }; } catch { body = null; }
    if (!response.ok || body === null) throw new Error(body?.error || `HTTP ${response.status}`);
    return body;
  }

  /**
   * Send a command.
   */
  sendCommand(name: string, args?: Record<string, string>, sessionId?: string): boolean {
    return this.send({ type: 'command', name, args, sessionId });
  }

  /** Stop one of this user's agents (`agent.stop`); stopping a session's running root also drops the turns queued behind it. */
  stopAgent(agentId: string): boolean {
    return this.send({ type: 'agent.stop', agentId });
  }

  /** Stop this user's turn in one session (`session.stop`): its running agents and the messages queued in it, nothing elsewhere. */
  stopSession(sessionId: string): boolean {
    return this.send({ type: 'session.stop', sessionId });
  }

  /**
   * Respond to a permission request — the kind raised by the tool
   * executor's permission gate (ASK/DENY). Distinct from
   * `respondApproval`, which is for root agent-side "ask the user
   * a question" prompts (`agent.approval_required`).
   *
   * Bug fix: this used to send `approval.respond`, which is the
   * ROOT AGENT's approval channel, not the permission manager's.
   * The server silently dropped it because no waiter matched, and the
   * agent stayed blocked until the user re-approved through a
   * different surface (e.g. web UI sending the correct
   * `permission.respond`).
   */
  respondPermission(requestId: string, approved: boolean): boolean {
    return this.send({ type: 'permission.respond', requestId, approved });
  }

  /**
   * Respond to a root agent approval request (multi-option
   * "user, please decide" prompts emitted via
   * `agent.approval_required`).
   */
  respondApproval(requestId: string, approved: boolean, response?: string): boolean {
    return this.send({
      type: 'approval.respond',
      requestId,
      response: response ?? (approved ? 'yes' : 'no'),
      approved,
    });
  }

  /**
   * Subscribe to event patterns.
   */
  subscribe(patterns: string[]): boolean {
    return this.send({ type: 'subscribe', patterns });
  }

  /**
   * Send a ping.
   */
  ping(): boolean {
    return this.send({ type: 'ping' });
  }

  getStatus(): ConnectionStatus {
    return this.status;
  }

  // ── Internal ────────────────────────────────────────────────────

  /**
   * Put a frame on the socket. False when it could not be — the socket is not
   * open (disconnected, reconnecting) — so a caller can say so or hold the
   * frame instead of believing it went out.
   */
  /** A `chat.queue.*` frame: list, hold, cancel or steer a kept message. False when not connected. */
  sendQueue(msg: Extract<ClientMessage, { type: 'chat.queue.list' | 'chat.queue.edit' | 'chat.queue.cancel' | 'chat.queue.promote' }>): boolean {
    return this.send(msg);
  }

  private send(msg: ClientMessage): boolean {
    if (this.ws?.readyState !== WebSocket.OPEN) return false;
    this.ws.send(JSON.stringify(msg));
    return true;
  }

  private handleMessage(raw: string): void {
    let msg: GatewayMessage;
    try {
      msg = JSON.parse(raw);
    } catch {
      return;
    }

    switch (msg.type) {
      case 'auth_ok':
        this.authenticated = true;
        this.setStatus('connected');
        this.reconnectAttempts = 0;
        this.maxFrameBytes = msg.maxFrameBytes ?? null;
        // Subscribe to all events
        this.subscribe(['*']);
        break;

      case 'auth_error':
        this.setStatus('error');
        // Over the per-user connection cap: the login is fine, too many
        // clients are open. Keep it and say so.
        if (msg.reason === 'Too many connections') {
          this.options.onError?.('Too many open connections for this account (gateway.maxConnectionsPerUser) — close a tab or terminal and reconnect.');
          break;
        }
        // The stored login is dead (expired, revoked, the account was
        // deactivated, or the server was reset). Drop it rather than
        // reconnect-looping against it, and ask for a new one.
        clearCliSession();
        this.authenticatedAs = null;
        this.options.onIdentityChange?.(null);
        this.requireLogin(`Login rejected (${msg.reason})`);
        break;

      case 'event':
        // chat.response reaches consumers through onEvent like every other
        // event (the TUI adapter decodes it after its session filter).
        this.options.onEvent?.(msg.event);
        break;

      case 'command.result':
        this.options.onCommandResult?.(msg.name, msg.result, msg.error, msg.data);
        break;

      case 'events_dropped':
        // Backpressure on the server side: the transcript now has holes and a
        // spinner may never see its completion. Say so instead of hanging quietly.
        this.options.onError?.(`Gateway dropped ${msg.count} event(s) (${msg.reason}) — the transcript may be incomplete.`);
        break;

      case 'pong':
        // Connection alive
        break;

      case 'error':
        this.options.onError?.(`${msg.code}: ${msg.message}`, {
          code: msg.code, ...(msg.sessionId ? { sessionId: msg.sessionId } : {}), ...(msg.turnId ? { turnId: msg.turnId } : {}),
        });
        break;

      case 'chat.delivery':
        this.options.onDelivery?.(msg);
        break;

      case 'chat.queue.result':
        this.options.onQueueResult?.(msg);
        break;
    }
  }

  private requireLogin(reason: string): void {
    if (this.options.onLoginRequired) this.options.onLoginRequired(reason);
    else this.options.onError?.(`${reason} — sign in with /login in the TUI first.`);
  }

  private setStatus(status: ConnectionStatus): void {
    this.status = status;
    this.options.onStatusChange?.(status);
  }

  private scheduleReconnect(): void {
    if (this.reconnectAttempts >= this.maxReconnectAttempts) {
      this.options.onError?.('Max reconnect attempts reached');
      return;
    }
    const delay = Math.min(1000 * Math.pow(2, this.reconnectAttempts), 30_000);
    this.reconnectAttempts++;
    this.reconnectTimer = setTimeout(() => {
      this.connect();
    }, delay);
  }
}
