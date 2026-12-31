/**
 * Adapter between octipus's WebSocket GatewayClient and the pi-tui
 * shell. UI components subscribe to `on(fn)` and never touch the raw
 * client. All event-decoding that previously lived inline in
 * src/tui/app.tsx:125-208 moves here so the renderer stays dumb.
 *
 * Every gateway event is normalized into a discriminated
 * `AgentSessionEvent` so the rest of the app can pattern-match on
 * `kind` without re-parsing payload shapes.
 */
import { type ConnectionStatus, type FileRef, GatewayClient, type GatewayClientOptions, type UploadedAttachment } from '@/client/gateway-client';
import type { QueuedChatMessage, SendMode, SendOutcome } from '@/shared/gateway-protocol';
import type { ChatAttachment } from '@/shared/chat-attachments';

export type Role = 'user' | 'assistant' | 'system';
export type ToolState = 'pending' | 'executing' | 'completed' | 'error';

export interface ToolEventState {
  state: ToolState;
  /** What to show: the server's title when it sent one ("Read poem.md"), else the tool name. */
  name: string;
  preview?: string;
  mcpServer?: string;
  /** The tool's own name, for pairing a result with its call when `name` is a title. */
  toolName?: string;
  /** The call id, when the gateway sends one (CLI agents' `id`, `tool_call_complete`'s `toolCallId`). */
  callId?: string;
  /** The call's arguments as sent. */
  args?: Record<string, unknown>;
  /** The server's one-line summary of the input (`tool_call_complete`), for calls announced without arguments. */
  input?: string;
  /** The result's text, as much as the gateway sent. */
  output?: string;
  /** A unified diff of what the call changed (`+` / `-` / ` ` lines). */
  diff?: string;
  durationMs?: number;
  /** The server's title, once the call completed. */
  title?: string;
}

export interface AgentEndStats {
  tokens: number;
  cost: number;
  durationMs?: number;
  iterations?: number;
}

/** Authoritative per-session usage from the backend's cost log. */
export interface SessionStats {
  tokens: number;
  cost: number;
  requests: number;
  /** Tokens in the last prompt sent, and the model's window — absent until a turn runs. */
  contextTokens?: number;
  contextWindow?: number;
}

export type AgentSessionEvent =
  | { kind: 'status';         status: ConnectionStatus }
  /** `turnId`: on a turn's reply, the id its `chat.send` carried (echoed by the server). `control`: the reply is a command's own (`/status`). */
  | { kind: 'message';        role: Role; content: string; messageId?: string; progress?: boolean; turnId?: string; control?: boolean }
  | { kind: 'delta';          delta: string; iteration: number }
  | { kind: 'permission';     requestId: string; toolName: string; detail: string }
  | { kind: 'permission.resolved'; requestId: string; status: 'approved' | 'denied' | 'expired' }
  | { kind: 'approval';       requestId: string; summary: string; question: string; options: string[] }
  /**
   * An agent started. `root`: the turn's root agent (the server marks it
   * `root: true`); `subagent`: anything else it spawned (a swarm node or a
   * worker), which gets a row of its own.
   */
  | { kind: 'agent.start';    role: string; model: string; nodeId?: string; subagent?: boolean; root?: boolean }
  /** An agent finished; `root` only for the turn's root (never inferred from a missing id). */
  | { kind: 'agent.end';      stats: AgentEndStats; nodeId?: string; role?: string; root?: boolean }
  /** An agent was stopped on request (`agent.stop`, Esc). */
  | { kind: 'agent.stopped';  agentId: string; root?: boolean }
  /** A turn of this session failed or was dropped (`chat.error`, sent to every tab). */
  | { kind: 'chat.error';     message: string; cancelled: boolean; turnId?: string }
  /**
   * A root's steering receipt (`chat.steering`, S7). `returned` (S8): the
   * turn ended without reading the steer of `turnId`, stored as `messageId`;
   * it left the conversation and waits in the queue as its own message.
   */
  | { kind: 'steering';       stage: 'submitted' | 'read' | 'returned'; id?: string; count?: number; messageId?: string; turnId?: string }
  /** What became of this client's `chat.send` (`chat.delivery`). */
  | { kind: 'delivery';       outcome: SendOutcome; turnId?: string; reason?: string; followupId?: string; parked?: boolean }
  /** The server's kept messages of this user in this session, in order (`chat.queue.updated`, `chat.queue.list`). */
  | { kind: 'queue';          items: QueuedChatMessage[] }
  /** The answer to a `chat.queue.edit`, `chat.queue.cancel` or `chat.queue.promote` of this client. */
  | { kind: 'queue.result';   op: string; id?: string; result: 'done' | 'dispatched' | 'missing' | 'refused'; reason?: string }
  /** The message sent with `turnId` is stored as `messageId` (`chat.sent`). */
  | { kind: 'sent';           messageId: string; turnId: string }
  /** `messageId` and everything after it left the conversation; the message of `turnId` takes its place (`chat.rewound`). */
  | { kind: 'rewound';        messageId: string; turnId?: string }
  /**
   * A `session.stop` was handled: `stopped` running agents of this user in the
   * session, `droppedQueued` of their queued messages (both 0: nothing had started).
   */
  | { kind: 'session.stopped'; stopped: number; droppedQueued: number; rootAgentId?: string }
  | { kind: 'agent.iteration'; agentId: string; iteration: number }
  | { kind: 'session.stats';  stats: SessionStats }
  /** The session's work plan was saved; the summary is stale. */
  | { kind: 'plan.updated';   revision: number }
  | { kind: 'identity';       user: string | null }
  /** No usable CLI login: the client will not connect until one is stored. */
  | { kind: 'login_required'; reason: string }
  | { kind: 'tool';           tool: ToolEventState; agentId?: string }
  | { kind: 'command.result'; name: string; result: unknown; error?: string; data?: unknown }
  /** The agent proposes the whole new text of a file. */
  | { kind: 'agent.write';    path: string; newText: string }
  /** The agent replaces `oldText` with `newText` somewhere in a file (`str_replace`, `edit`): a fragment, not the file. */
  | { kind: 'agent.edit';     path: string; oldText: string; newText: string }
  | { kind: 'expert';         expertId: string | null }
  /**
   * An error to show. `code` and `turnId` are set for a gateway `error` frame
   * (`turnId` when it answers a chat.send that carried one); only such an
   * error can end a turn — a dropped socket, a rate limit or a stale
   * permission answer are not the turn failing.
   */
  | { kind: 'error';          message: string; code?: string; turnId?: string; sessionId?: string };

export interface GatewayAdapterOptions {
  url?: string;
  getWorkspace?: () => string | null | undefined;
  /**
   * Optional session-scope filter. When set, events whose envelope
   * `sessionId` (or payload `rootSessionId` for swarm events) does
   * NOT match this id are dropped before decoding. Without it the
   * TUI surfaces agent + swarm events from every concurrent session
   * on the same WS connection — e.g. someone running a webchat
   * session in another tab leaks "Subagent spawned" lines into the
   * TUI. Permission requests still flow through unconditionally
   * because their event envelope doesn't always carry a sessionId.
   */
  getSessionId?: () => string | null | undefined;
}

const PERMISSION_DETAIL_MAX = 80;

export class GatewayAdapter {
  private readonly client: GatewayClient;
  private readonly listeners = new Set<(event: AgentSessionEvent) => void>();
  /**
   * Workspace slug attached to the next connect. The GatewayClient
   * reads this on every connect via `getWorkspace`, so a runtime
   * switch is just `setWorkspace(slug)` + a disconnect/reconnect
   * cycle (see `reconnectWithWorkspace`).
   */
  private workspaceSlug: string | null;
  private readonly externalGetWorkspace?: () => string | null | undefined;
  private readonly getSessionId?: () => string | null | undefined;

  constructor(options: GatewayAdapterOptions = {}) {
    this.externalGetWorkspace = options.getWorkspace;
    this.workspaceSlug = options.getWorkspace?.() ?? null;
    this.getSessionId = options.getSessionId;
    const clientOptions: GatewayClientOptions = {
      url: options.url,
      getWorkspace: () => this.workspaceSlug ?? this.externalGetWorkspace?.() ?? null,
      onStatusChange: (status) => this.emit({ kind: 'status', status }),
      onCommandResult: (name, result, error, data) => this.emit({ kind: 'command.result', name, result, error, data }),
      onError: (message, frame) => this.emit({ kind: 'error', message, ...(frame ? { code: frame.code } : {}), ...(frame?.turnId ? { turnId: frame.turnId } : {}), ...(frame?.sessionId ? { sessionId: frame.sessionId } : {}) }),
      onDelivery: (delivery) => {
        const mine = this.getSessionId?.();
        if (mine && delivery.sessionId !== mine) return;
        this.emit({ kind: 'delivery', outcome: delivery.outcome, ...(delivery.turnId ? { turnId: delivery.turnId } : {}), ...(delivery.reason ? { reason: delivery.reason } : {}), ...(delivery.followupId ? { followupId: delivery.followupId } : {}), ...(delivery.parked ? { parked: true } : {}) });
      },
      onQueueResult: (answer) => {
        const mine = this.getSessionId?.();
        if (mine && answer.sessionId !== mine) return;
        // A list the server cannot give (no followup store) comes as a result without items.
        if (answer.op === 'chat.queue.list' && answer.items) { this.emit({ kind: 'queue', items: answer.items }); return; }
        this.emit({ kind: 'queue.result', op: answer.op, result: answer.result, ...(answer.id ? { id: answer.id } : {}), ...(answer.reason ? { reason: answer.reason } : {}) });
      },
      onEvent: (event) => this.decode(event),
      onIdentityChange: (identity) => this.emit({ kind: 'identity', user: identity?.username ?? null }),
      onLoginRequired: (reason) => this.emit({ kind: 'login_required', reason }),
    };
    this.client = new GatewayClient(clientOptions);
  }

  /** Update the workspace slug used on the next connect. */
  setWorkspace(slug: string | null): void {
    this.workspaceSlug = slug;
  }

  getWorkspace(): string | null {
    return this.workspaceSlug;
  }

  /**
   * Switch the active workspace and re-establish the gateway
   * connection so the new slug takes effect immediately. Reuses the
   * client's existing reconnect path so backoff + auth retry behave
   * identically to a normal reconnect.
   */
  async reconnectWithWorkspace(slug: string | null): Promise<void> {
    this.setWorkspace(slug);
    try { this.client.disconnect(); } catch { /* already disconnected */ }
    await this.client.connect();
  }

  /**
   * Reconnect so a just-stored (or just-cleared) login takes effect: the
   * principal is fixed at the gateway handshake, so signing in mid-session
   * only changes anything after a fresh connect.
   */
  reauthenticate(): Promise<void> { return this.client.reauthenticate(); }

  /** The signed-in user, or null when signed out. */
  getIdentity(): { username: string; userId: string } | null { return this.client.getIdentity(); }

  // ── Subscription ────────────────────────────────────────────────

  on(listener: (event: AgentSessionEvent) => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  // ── Connection ──────────────────────────────────────────────────

  connect(): Promise<void> { return this.client.connect(); }
  disconnect(): void { this.client.disconnect(); }
  getStatus(): ConnectionStatus { return this.client.getStatus(); }

  // ── Outgoing messages ───────────────────────────────────────────

  /** False when the message did not go out (not connected, or over the frame cap — `onError` said why). */
  sendChat(sessionId: string, content: string, projectPath?: string, fileRefs?: FileRef[], mode?: SendMode, turnId?: string, replaces?: string): boolean {
    return this.client.sendChat(sessionId, content, projectPath, fileRefs, mode, turnId, replaces);
  }

  isConnected(): boolean { return this.client.getStatus() === 'connected'; }

  /** Ask for this user's kept messages of a session; they come as a `queue` event. */
  queueList(sessionId: string): boolean { return this.client.sendQueue({ type: 'chat.queue.list', sessionId }); }
  /** Keep a kept message from starting (an edit takes it back: hold, then cancel). */
  queueHold(sessionId: string, id: string): boolean { return this.client.sendQueue({ type: 'chat.queue.edit', sessionId, id, action: 'hold' }); }
  /** Let a held kept message start again. */
  queueRelease(sessionId: string, id: string): boolean { return this.client.sendQueue({ type: 'chat.queue.edit', sessionId, id, action: 'release' }); }
  /** Drop a kept message before it runs. */
  queueCancel(sessionId: string, id: string): boolean { return this.client.sendQueue({ type: 'chat.queue.cancel', sessionId, id }); }
  /** Steer a kept message into the running turn now. */
  queuePromote(sessionId: string, id: string): boolean { return this.client.sendQueue({ type: 'chat.queue.promote', sessionId, id }); }

  /** Stop an agent of this user (the running turn's root, for Esc). */
  stopAgent(agentId: string): boolean {
    return this.client.stopAgent(agentId);
  }

  /** Stop this user's turn in one session — never their agents elsewhere (Esc before the root is known). */
  stopSession(sessionId: string): boolean {
    return this.client.stopSession(sessionId);
  }

  /** Upload images for the next turn (REST); see `GatewayClient.uploadAttachments`. */
  uploadAttachments(sessionId: string, attachments: ChatAttachment[], title: string): Promise<{ sessionId: string; uploaded: UploadedAttachment[] }> {
    return this.client.uploadAttachments(sessionId, attachments, title);
  }

  /** Read a REST resource as the signed-in user (`GatewayClient.getJson`). */
  getJson<T>(path: string): Promise<T> {
    return this.client.getJson<T>(path);
  }

  /** Write a REST resource as the signed-in user (`GatewayClient.postJson`). */
  postJson<T>(path: string, body: unknown): Promise<T> {
    return this.client.postJson<T>(path, body);
  }

  sendCommand(name: string, args?: Record<string, string>): boolean {
    return this.client.sendCommand(name, args, this.getSessionId?.() ?? undefined);
  }

  respondApproval(requestId: string, approved: boolean, response: string): boolean {
    return this.client.respondApproval(requestId, approved, response);
  }

  respondPermission(requestId: string, approved: boolean): boolean {
    return this.client.respondPermission(requestId, approved);
  }

  // ── Internals ───────────────────────────────────────────────────

  private emit(event: AgentSessionEvent): void {
    for (const listener of this.listeners) listener(event);
  }

  private decode(event: { type: string; payload?: unknown; sessionId?: string }): void {
    const myId = this.getSessionId?.();
    if (myId && !eventBelongsToSession(event, myId)) return;
    for (const decoded of decodeGatewayEvent(event)) this.emit(decoded);
  }
}

/**
 * Drop events that belong to a different session. Returns true when:
 *   - the event carries no sessionId (e.g. permission requests, status
 *     pings) — let them through; the rest of the app filters by id
 *     where it matters,
 *   - the envelope sessionId matches, or
 *   - the payload rootSessionId matches (swarm events).
 */
function eventBelongsToSession(
  event: { type: string; payload?: unknown; sessionId?: string },
  mySessionId: string,
): boolean {
  if (event.sessionId && event.sessionId !== mySessionId) {
    const payload = asRecord(event.payload);
    const root = payload ? pickString(payload, 'rootSessionId') : undefined;
    if (!root) return false;
    return root === mySessionId;
  }
  // No envelope sessionId — keep (permission/status flow).
  if (!event.sessionId) {
    const payload = asRecord(event.payload);
    const root = payload ? pickString(payload, 'rootSessionId') : undefined;
    if (root && root !== mySessionId) return false;
  }
  return true;
}

/**
 * Pure decoder: gateway raw event → AgentSessionEvent[]. Extracted so
 * tests can exercise the shape matching without spinning up a real
 * GatewayClient/WebSocket. Mirrors src/tui/app.tsx:125-208 — keep both
 * sides in sync until the old TUI is removed in Phase 8.
 */
export function decodeGatewayEvent(event: { type: string; payload?: unknown }): AgentSessionEvent[] {
  const payload = (event.payload ?? {}) as Record<string, unknown>;
  const out: AgentSessionEvent[] = [];

  switch (event.type) {
    case 'rootAgent.status': {
      const message = pickString(payload, 'message');
      const messageId = pickString(payload, 'messageId');
      // `system`: the server's own line, such as a selected skill that is missing.
      if (message && messageId) out.push(payload.role === 'system'
        ? { kind: 'message', role: 'system', content: message, messageId }
        : { kind: 'message', role: 'assistant', content: message, messageId, progress: true });
      return out;
    }
    case 'permission.resolved': {
      const requestId = pickString(payload, 'requestId');
      const status = pickString(payload, 'status');
      if (requestId && (status === 'approved' || status === 'denied' || status === 'expired')) {
        out.push({ kind: 'permission.resolved', requestId, status });
      }
      return out;
    }
    case 'permission.request': {
      const toolName = pickString(payload, 'toolName') ?? pickString(payload, 'action') ?? 'unknown';
      const requestId = pickString(payload, 'requestId') ?? '';
      const args = asRecord(payload.args);
      let detail = toolName;
      if (args) {
        const path = pickString(args, 'path') ?? pickString(args, 'file_path') ?? pickString(args, 'filename');
        const command = pickString(args, 'command');
        if (path) {
          detail = `${toolName} → ${path}`;
        } else if (command) {
          detail = `${toolName} → ${command.length > PERMISSION_DETAIL_MAX
            ? `${command.slice(0, PERMISSION_DETAIL_MAX - 3)}...`
            : command}`;
        }
      }
      out.push({ kind: 'permission', requestId, toolName, detail });
      return out;
    }

    // The agent has asked the USER something and is blocked until answered.
    // The backend has emitted this all along; nothing here listened, so the
    // screen showed `Waiting: running request_user_approval (40.0s)` counting
    // up with no prompt, until the turn timed out.
    case 'agent.approval_required': {
      const requestId = pickString(payload, 'requestId') ?? '';
      // A secret is entered in the web app only. Not a prompt here: it would
      // block the terminal while the user is over there.
      if (payload.kind === 'secret') {
        out.push({
          kind: 'message',
          role: 'system',
          content: `${pickString(payload, 'summary') ?? 'An agent asks for a secret.'}\n${pickString(payload, 'question') ?? ''}`,
        });
        return out;
      }
      const rawOptions = payload.options;
      out.push({
        kind: 'approval',
        requestId,
        summary: pickString(payload, 'summary') ?? '',
        question: pickString(payload, 'question') ?? 'The agent needs a decision.',
        options: Array.isArray(rawOptions) ? rawOptions.filter((o): o is string => typeof o === 'string') : [],
      });
      return out;
    }

    case 'agent.spawned': {
      const role = pickString(payload, 'role')
        ?? pickString(asRecord(payload.data), 'role')
        ?? 'worker';
      const model = pickString(payload, 'model')
        ?? pickString(asRecord(payload.data), 'model')
        ?? '';
      // The root names itself `agentId` (root-runner.ts), a worker `workerId`
      // (worker-spawner.ts); only the root says `root: true`.
      const nodeId = pickString(payload, 'agentId') ?? pickString(payload, 'workerId')
        ?? pickString(asRecord(payload.data), 'agentId') ?? pickString(asRecord(payload.data), 'workerId');
      const root = payload.root === true || asRecord(payload.data)?.root === true;
      out.push(root ? { kind: 'agent.start', role, model, nodeId, root } : { kind: 'agent.start', role, model, nodeId, root, subagent: nodeId !== undefined });
      out.push({
        kind: 'message', role: 'system',
        content: `Agent spawned: ${role}${model ? ` (${model})` : ''}`,
      });
      return out;
    }

    case 'agent.stopped': {
      const agentId = pickString(payload, 'agentId');
      if (agentId) out.push({ kind: 'agent.stopped', agentId, ...(typeof payload.root === 'boolean' ? { root: payload.root } : {}) });
      return out;
    }

    case 'chat.error': {
      const turnId = pickString(payload, 'turnId');
      out.push({ kind: 'chat.error', message: pickString(payload, 'error') ?? 'The turn failed', cancelled: payload.cancelled === true, ...(turnId ? { turnId } : {}) });
      return out;
    }

    case 'session.stopped': {
      const rootAgentId = pickString(payload, 'rootAgentId');
      out.push({ kind: 'session.stopped', stopped: pickNumber(payload, 'stopped') ?? 0, droppedQueued: pickNumber(payload, 'droppedQueued') ?? 0, ...(rootAgentId ? { rootAgentId } : {}) });
      return out;
    }

    case 'session.plan_updated':
      out.push({ kind: 'plan.updated', revision: pickNumber(payload, 'revision') ?? 0 });
      return out;

    case 'session.stats': {
      out.push({
        kind: 'session.stats',
        stats: {
          tokens: pickNumber(payload, 'totalTokens') ?? 0,
          cost: pickNumber(payload, 'totalCostUsd') ?? 0,
          requests: pickNumber(payload, 'requestCount') ?? 0,
          contextTokens: pickNumber(payload, 'contextTokens'),
          contextWindow: pickNumber(payload, 'contextWindow'),
        },
      });
      return out;
    }

    case 'agent.completed': {
      // `worker_completed` carries its counts at the top (`WorkerResult`).
      const stats = asRecord(payload.stats) ?? asRecord(payload.data) ?? payload;
      const tokens = pickNumber(stats, 'totalTokens') ?? pickNumber(stats, 'total_tokens') ?? 0;
      const cost = pickNumber(stats, 'totalCostUsd') ?? pickNumber(stats, 'total_cost_usd') ?? 0;
      const durationMs = pickNumber(stats, 'durationMs') ?? pickNumber(stats, 'duration_ms');
      const iterations = pickNumber(stats, 'iterations') ?? pickNumber(asRecord(payload.data), 'iterations');
      const role = pickString(payload, 'role') ?? pickString(asRecord(payload.data), 'role');
      // `worker_completed` names every agent `workerId` — the root too, marked
      // `root: true`. Reading only `agentId` left every id undefined, and the
      // app took any worker finishing for the root ending the turn.
      const nodeId = pickString(payload, 'workerId') ?? pickString(payload, 'agentId')
        ?? pickString(asRecord(payload.data), 'workerId') ?? pickString(asRecord(payload.data), 'agentId');
      const root = payload.root === true || asRecord(payload.data)?.root === true;
      out.push({ kind: 'agent.end', stats: { tokens, cost, durationMs, iterations }, nodeId, role, root });
      // Show runtime + iteration count for parity with the web chat sidepanel.
      const parts: string[] = ['Agent completed'];
      if (role) parts.push(role);
      if (durationMs != null) parts.push(formatDurationMs(durationMs));
      if (iterations != null) parts.push(`${iterations} iter`);
      if (tokens > 0) parts.push(`${tokens} tok`);
      out.push({ kind: 'message', role: 'system', content: `${parts[0]}: ${parts.slice(1).join(' · ') || '—'}` });
      return out;
    }

    // Swarm-level spawn/complete events — these fire for root agent AND
    // every nested agent/subagent. The TUI previously only listened to the
    // worker-spawner-flavoured `agent.spawned` event, so swarm-routed
    // subagents were invisible. Mirror them into the same agent.start /
    // agent.end shapes so the rest of the UI doesn't have to care which
    // path spawned the worker.
    // Persona narration — root agent dispatch / completion / budget
    // lines. The web chat surfaces these as italic narration bubbles;
    // the TUI shows them as system messages so the user gets the same
    // running commentary while children work.
    case 'swarm.narration': {
      const text = pickString(payload, 'text');
      if (text && text.trim()) {
        out.push({ kind: 'message', role: 'system', content: text.trim() });
      }
      return out;
    }

    case 'swarm.node_spawned': {
      const kind = pickString(payload, 'kind') ?? 'agent';
      // Root agent already gets a separate agent.spawned event from the
      // worker spawner; skip the duplicate so we don't show it twice.
      if (kind === 'root' || kind === 'rootAgent') return out;
      const role = pickString(payload, 'role') ?? 'worker';
      const model = pickString(payload, 'model') ?? '';
      const nodeId = pickString(payload, 'nodeId');
      const topicPath = pickString(payload, 'topicPath');
      out.push({ kind: 'agent.start', role, model, nodeId, subagent: true, root: false });
      const label = topicPath && topicPath !== 'root' ? `${role} → ${topicPath}` : role;
      out.push({
        kind: 'message', role: 'system',
        content: `Subagent spawned: ${label}${model ? ` (${model})` : ''}`,
      });
      return out;
    }

    case 'swarm.node_completed': {
      const kind = pickString(payload, 'kind') ?? 'agent';
      if (kind === 'root' || kind === 'rootAgent') return out; // dedupe with agent.completed
      const role = pickString(payload, 'role') ?? 'worker';
      const tokens = pickNumber(payload, 'usedTokens') ?? 0;
      const durationMs = pickNumber(payload, 'durationMs');
      const status = pickString(payload, 'status') ?? 'completed';
      const nodeId = pickString(payload, 'nodeId');
      out.push({ kind: 'agent.end', stats: { tokens, cost: 0, durationMs }, nodeId, role, root: false });
      const parts: string[] = [`Subagent ${status}`, role];
      if (durationMs != null) parts.push(formatDurationMs(durationMs));
      if (tokens > 0) parts.push(`${tokens} tok`);
      out.push({ kind: 'message', role: 'system', content: parts.join(' · ') });
      return out;
    }

    // The backend has emitted this since blocked-vs-stuck Phase 1, and the
    // protocol has carried it, but nothing rendered it — so a worker waiting
    // on a lock or a slow provider still looked identical to a hung one, which
    // was the entire point of adding the event. Rendered as a system line
    // because it is periodic (one every 20s while genuinely blocked) and
    // belongs in the transcript next to the silence it explains.
    case 'agent.blocked': {
      const reason = pickString(payload, 'reason');
      if (!reason) return out;
      const blockedForMs = pickNumber(payload, 'blockedForMs') ?? 0;
      const waited = blockedForMs > 0 ? ` (${formatDurationMs(blockedForMs)})` : '';
      out.push({ kind: 'message', role: 'system', content: `Waiting: ${reason}${waited}` });
      return out;
    }

    case 'agent.iteration': {
      const agentId = pickString(payload, 'agentId') ?? '';
      const iteration = pickNumber(payload, 'iteration');
      if (iteration != null) {
        out.push({ kind: 'agent.iteration', agentId, iteration });
      }
      return out;
    }

    case 'agent.action': {
      const data = asRecord(payload.data) ?? payload;
      // Which agent ran the tool. Carried so the TUI can fold a subagent's
      // calls into its own row instead of interleaving them with the root
      // agent's in the transcript.
      const actor = pickString(payload, 'agentId') ?? pickString(data, 'agentId');
      const type = pickString(data, 'type');
      const mcpServer = pickString(data, 'mcpServer');
      if (type === 'tool_call' || type === 'cli_tool_use') {
        const name = pickString(data, 'toolName') ?? pickString(data, 'tool_name') ?? 'tool';
        const args = asRecord(data.args) ?? asRecord(data.input);
        // Prefer the adapter-supplied human title (e.g. codex "git status")
        // over a re-derived arg summary.
        const preview = pickString(data, 'title') ?? summarizeToolArgs(name, args);
        const callId = pickString(data, 'id') ?? pickString(data, 'toolCallId');
        out.push({ kind: 'tool', agentId: actor, tool: { state: 'pending', name, preview, mcpServer, toolName: name, ...(callId ? { callId } : {}), ...(args ? { args } : {}) } });
        const write = extractAgentWrite(name, args);
        if (write) out.push(write);
      } else if (type === 'cli_tool_result' || type === 'tool_result') {
        const name = pickString(data, 'toolName') ?? pickString(data, 'tool_name') ?? 'tool';
        const isError = Boolean(data.error || data.isError);
        // CLI adapters emit the captured output on `output` (codex/claude);
        // fall back to the legacy `result` string for older servers.
        const output = pickString(data, 'output') ?? pickString(data, 'result') ?? pickString(data, 'error');
        const preview = output?.split('\n')[0]?.slice(0, 80);
        const callId = pickString(data, 'id') ?? pickString(data, 'toolCallId');
        out.push({
          kind: 'tool',
          agentId: actor,
          tool: { state: isError ? 'error' : 'completed', name, preview, mcpServer, toolName: name, ...(callId ? { callId } : {}), ...(output !== undefined ? { output } : {}) },
        });
      } else if (type === 'tool_call_complete') {
        // Phase 5 per-tool completion event. Web chat uses it for the
        // streaming status update; the TUI maps it onto its `tool`
        // state machine so the existing renderer marks the row done.
        //
        // Thread 1 (rich work stream): prefer the renderer-supplied human
        // title ("Read poem.md") over the raw tool name, and summarize the
        // structured result for the row preview — falling back to the legacy
        // `resultPreview` string so older servers still render.
        const name = pickString(data, 'name') ?? 'tool';
        const title = pickString(data, 'title');
        const label = title ?? name;
        const status = pickString(data, 'status') ?? 'ok';
        const durationMs = pickNumber(data, 'durationMs');
        const error = pickString(data, 'error');
        const resultPreview = pickString(data, 'resultPreview');
        const resultSummary = summarizeResultPreview(asRecord(data.result));
        const isError = status === 'error' || status === 'cancelled';
        const preview = isError
          ? (error ? error.slice(0, 80) : status)
          : (resultSummary ?? (resultPreview ? resultPreview.slice(0, 80) : undefined));
        const result = asRecord(data.result);
        const output = isError ? error ?? status : resultText(result) ?? resultPreview;
        const diff = pickString(result, 'kind') === 'diff' ? pickString(result, 'patch') : undefined;
        const inputRecord = asRecord(data.input);
        const inputValue = pickString(inputRecord, 'value');
        const input = inputValue ? `${inputValue}${pickString(inputRecord, 'detail') ? ` (${pickString(inputRecord, 'detail')})` : ''}` : undefined;
        const callId = pickString(data, 'toolCallId') ?? pickString(data, 'id');
        // How long it took is on the tool group's row now; the "<role> arm ·
        // <title> · 0.2s" line this used to add said it once more per call.
        out.push({
          kind: 'tool',
          agentId: actor,
          tool: {
            state: isError ? 'error' : 'completed', name: label, preview, mcpServer, toolName: name,
            ...(callId ? { callId } : {}), ...(title ? { title } : {}), ...(durationMs !== undefined ? { durationMs } : {}),
            ...(output !== undefined ? { output } : {}), ...(diff ? { diff } : {}), ...(input ? { input } : {}),
          },
        });
      }
      return out;
    }

    // A slice of the root agent's reply as it is produced; the whole text
    // still arrives as chat.response.
    case 'chat.delta': {
      const delta = pickString(payload, 'delta');
      if (delta) out.push({ kind: 'delta', delta, iteration: pickNumber(payload, 'iteration') ?? 0 });
      return out;
    }

    // The gateway steered a running turn with the user's message instead of
    // starting a new one; without this the two are indistinguishable.
    // `from`: steered from elsewhere (a channel's /steer, the API), so this
    // client has not shown the text yet (S9).
    case 'chat.message': {
      if (payload.injected !== true) return out;
      // A kept message joined the running turn (a promote, or one parked
      // while the turn was starting, S5 point 5): for this client's own
      // message, the answer that it steered.
      const promoted = payload.promoted === true ? pickString(payload, 'turnId') : undefined;
      if (promoted) out.push({ kind: 'delivery', outcome: 'steered', turnId: promoted });
      const from = pickString(payload, 'from');
      const content = pickString(payload, 'content');
      if (from && content) {
        const messageId = pickString(payload, 'messageId');
        out.push({ kind: 'message', role: 'user', content, ...(messageId ? { messageId } : {}) });
        out.push({ kind: 'message', role: 'system', content: `Steering the running turn with your message from ${from}.` });
      } else {
        out.push({ kind: 'message', role: 'system', content: 'Steering the running turn with your message.' });
      }
      return out;
    }

    case 'chat.queue.updated': {
      const items = Array.isArray(payload.items) ? (payload.items as QueuedChatMessage[]).filter(item => item && typeof item.id === 'string' && typeof item.content === 'string') : null;
      if (items) out.push({ kind: 'queue', items });
      return out;
    }

    case 'chat.steering': {
      const stage = pickString(payload, 'stage');
      if (stage === 'returned') {
        const messageId = pickString(payload, 'messageId');
        const turnId = pickString(payload, 'turnId');
        if (messageId || turnId) out.push({ kind: 'steering', stage, ...(messageId ? { messageId } : {}), ...(turnId ? { turnId } : {}) });
        return out;
      }
      if (stage !== 'submitted' && stage !== 'read') return out;
      const id = pickString(payload, 'id');
      const count = pickNumber(payload, 'count');
      out.push({ kind: 'steering', stage, ...(id ? { id } : {}), ...(count !== undefined ? { count } : {}) });
      return out;
    }

    case 'chat.sent': {
      const messageId = pickString(payload, 'messageId');
      const turnId = pickString(payload, 'turnId');
      if (messageId && turnId) out.push({ kind: 'sent', messageId, turnId });
      return out;
    }

    case 'chat.rewound': {
      const messageId = pickString(payload, 'messageId');
      const turnId = pickString(payload, 'turnId');
      if (messageId) out.push({ kind: 'rewound', messageId, ...(turnId ? { turnId } : {}) });
      return out;
    }

    // Decode after the session filter, just like streamed chunks.
    case 'chat.response': {
      const response = payload.response;
      const content = typeof response === 'string' ? response : response && typeof response === 'object' ? (response as { response?: unknown }).response : '';
      const turnId = pickString(payload, 'turnId');
      if (typeof content === 'string') out.push({ kind: 'message', role: 'assistant', content, ...(turnId ? { turnId } : {}), ...(payload.control === true ? { control: true } : {}) });
      return out;
    }
  }

  return out;
}

/** The text a structured result preview carries, for the expanded tool group. */
function resultText(result: Record<string, unknown> | undefined): string | undefined {
  if (!result) return undefined;
  switch (pickString(result, 'kind')) {
    case 'text': return pickString(result, 'text');
    case 'exit': return [`exit ${pickNumber(result, 'code') ?? '?'}`, pickString(result, 'tail')].filter(Boolean).join('\n');
    case 'list': return Array.isArray(result.items) ? result.items.filter((item): item is string => typeof item === 'string').join('\n') : undefined;
    case 'file': return pickString(result, 'path');
    default: return undefined;
  }
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return value && typeof value === 'object' ? value as Record<string, unknown> : undefined;
}

/**
 * Collapse a structured work-stream `ToolResultPreview` (Thread 1) into a
 * single 80-char line for the activity row. Mirrors the web file/exit/list/…
 * renderers so the TUI and web read the same. Returns undefined when there's
 * nothing useful to show (empty result / unknown shape).
 */
function summarizeResultPreview(result: Record<string, unknown> | undefined): string | undefined {
  if (!result) return undefined;
  const kind = pickString(result, 'kind');
  switch (kind) {
    case 'text': {
      const text = pickString(result, 'text') ?? '';
      return text.split('\n')[0]?.slice(0, 80) || undefined;
    }
    case 'exit': {
      const code = pickNumber(result, 'code');
      return `exit ${code ?? '?'}`;
    }
    case 'list': {
      const items = Array.isArray(result.items) ? result.items : [];
      const total = pickNumber(result, 'total') ?? items.length;
      return `${total} item${total === 1 ? '' : 's'}`;
    }
    case 'diff': {
      const added = pickNumber(result, 'added') ?? 0;
      const removed = pickNumber(result, 'removed') ?? 0;
      return `+${added} −${removed}`;
    }
    case 'file': {
      const path = pickString(result, 'path') ?? '';
      const name = path.replace(/[/\\]+$/, '').split(/[/\\]/).pop();
      const bytes = pickNumber(result, 'bytes');
      return name ? `${name}${bytes != null ? ` (${bytes}B)` : ''}` : undefined;
    }
    case 'image':
      return 'image';
    default:
      return undefined;
  }
}

const WRITE_TOOL_NAMES = new Set(['write_file', 'write', 'edit', 'apply_patch', 'str_replace_editor']);

/**
 * Recognise write-style tool calls and pull out what they propose: the whole
 * new text of a file (`agent.write`), or a replacement of one fragment by
 * another (`agent.edit`). Returns null when the tool isn't a known editor
 * write or the call does not say enough to know either.
 *
 * A fragment is never reported as the file: `str_replace_editor`'s `new_str`
 * replaces `old_str`, and treating it as the new file made the editor offer
 * to replace the whole file with it. An insert (`new_str` at a line) or a
 * lone `replacement` names no text to replace and is left out.
 *
 * Conservative on purpose: keeps the diff overlay from triggering on
 * unrelated tool calls (read_file, bash).
 */
export function extractAgentWrite(toolName: string, args: Record<string, unknown> | undefined): Extract<AgentSessionEvent, { kind: 'agent.write' | 'agent.edit' }> | null {
  if (!args) return null;
  if (!WRITE_TOOL_NAMES.has(toolName)) return null;
  const path = pickString(args, 'path') ?? pickString(args, 'file_path') ?? pickString(args, 'filename');
  if (!path) return null;
  const whole = pickString(args, 'content') ?? pickString(args, 'text') ?? pickString(args, 'file_text');
  if (whole !== undefined) return { kind: 'agent.write', path, newText: whole };
  const oldText = pickString(args, 'old_str') ?? pickString(args, 'old_string');
  const newText = pickString(args, 'new_str') ?? pickString(args, 'new_string');
  if (oldText !== undefined && newText !== undefined) return { kind: 'agent.edit', path, oldText, newText };
  return null;
}

const ARG_PREVIEW_MAX = 80;

/**
 * Human-friendly one-line summary of a tool call's arguments. Used so the
 * streamed activity log can show "Bash → ls -la" instead of just "Bash".
 * Conservative: returns undefined when nothing useful can be extracted.
 */
function summarizeToolArgs(toolName: string, args: Record<string, unknown> | undefined): string | undefined {
  if (!args) return undefined;
  const path =
    pickString(args, 'path') ??
    pickString(args, 'file_path') ??
    pickString(args, 'filename') ??
    pickString(args, 'filepath');
  const command = pickString(args, 'command') ?? pickString(args, 'cmd');
  const pattern = pickString(args, 'pattern') ?? pickString(args, 'query') ?? pickString(args, 'q');
  const url = pickString(args, 'url');
  const raw = path ?? command ?? pattern ?? url;
  if (!raw) return undefined;
  return raw.length > ARG_PREVIEW_MAX ? `${raw.slice(0, ARG_PREVIEW_MAX - 1)}…` : raw;
}

function pickString(record: Record<string, unknown> | undefined, key: string): string | undefined {
  if (!record) return undefined;
  const value = record[key];
  return typeof value === 'string' ? value : undefined;
}

function pickNumber(record: Record<string, unknown> | undefined, key: string): number | undefined {
  if (!record) return undefined;
  const value = record[key];
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined;
}

/** Compact human duration for the activity/message line. */
function formatDurationMs(ms: number): string {
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const mins = Math.floor(ms / 60_000);
  const secs = Math.round((ms % 60_000) / 1000);
  return `${mins}m ${secs}s`;
}
