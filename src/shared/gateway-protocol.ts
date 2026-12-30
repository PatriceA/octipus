import { z } from 'zod';
import { CHAT_INLINE_ATTACHMENT_MAX_CHARS, CHAT_MESSAGE_MAX_CHARS } from './chat-gateway';
import { DISTILL_NUDGE_RENDER } from './distill-nudge';
import { INLINE_UI_ERROR_CLASSES, INLINE_UI_OUTCOMES } from './inline-ui/bridge';
import { INLINE_UI_LIMITS } from './inline-ui/limits';

// ── Trust Levels ──────────────────────────────────────────────────

/**
 * Trust never widens what a connection may see or touch: every authenticated
 * connection is `user`, whatever credential it used or where it came from.
 * Ownership checks compare user ids; admin-only commands read `is_admin` from
 * the database. (`local` — the machine token — and `system` — admin API tokens
 * and HMAC adapters — were removed: both reached every user's sessions.)
 */
export type TrustLevel = 'user' | 'agent';

// ── Client Types ──────────────────────────────────────────────────

/**
 * `peer` is a virtual connection of a member of another install, carried on
 * its install's peer link (docs/plans/federation-spec.md §7.2); it never
 * authenticates on a socket of its own (`ConnectionManager.registerVirtual`).
 */
export type ClientType = 'webchat' | 'tui' | 'channel' | 'mobile' | 'acp' | 'agent' | 'peer';

// ── Connection Context ────────────────────────────────────────────

export interface ConnectionContext {
  connectionId: string;
  userId: string;
  sessionId?: string;
  clientType: ClientType;
  trustLevel: TrustLevel;
  ip: string;
  connectedAt: number;
  lastActivityAt: number;
  eventSubscriptions: Set<string>;
  /**
   * Resources this connection receives through `GatewayHub.publishToResource`
   * (`artifact:<id>`, …). Filled only by a `subscribe` whose access check
   * passed — never by default, never by trust level.
   */
  resources: Set<string>;
  /**
   * Set on a connection that signed in with an `artifact_token`: the one
   * artifact it may subscribe to. Such a connection is not a user — it may
   * only ping and (un)subscribe that artifact's resource.
   */
  artifactId?: string;
  /**
   * The workspace this connection works in: the one named by the socket's
   * `?workspace=` (id or slug, owned by the user), else the user's default.
   * Resolved at auth; new sessions from `chat.send` are created in it.
   * Unset only on an artifact-viewer connection.
   */
  workspaceId?: string;
  /**
   * The API scopes of the token this connection signed in with (WS6), as on
   * the REST principal. Unset (all scopes) for a browser session and an
   * unscoped token; a frame that drives the agent needs `api:chat`
   * (`frameScopeError`).
   */
  scopes?: readonly string[];
  /**
   * The session this connection put into voice mode (`voice.set`): turn
   * events of that session are narrated to this connection as `voice.speak`.
   * Cleared on `voice.set {on:false}` and when the connection closes.
   */
  voiceSessionId?: string;
  /**
   * Set while the `permission.pending` snapshot for this connection is being
   * read: live `permission.*`, `agent.approval_required` and
   * `approval.resolved` events are held here and sent after the snapshot, so
   * a resolution during hydration cannot resurrect a request.
   */
  hydrationQueue?: UserGatewayEvent[];
  metadata: Record<string, unknown>;
}

// ── Gateway Events ────────────────────────────────────────────────

/**
 * Discriminator for events flowing through the gateway event bus.
 * New event types must be added here so subscribers can be type-checked
 * against typos and stale references.
 */
export type GatewayEventType =
  // Agent lifecycle
  | 'agent.spawned'
  | 'agent.completed'
  | 'agent.stopped'
  // A root's steering receipt (steering v2, S7): `stage` `submitted` (a
  // CLI took `count` steers as batch `id`) or `read` (the model has batch
  // `id`, or the next `count` steers). `returned` (S8): the turn ended
  // without reading the steer sent as `turnId` and stored as `messageId`;
  // that row left the conversation and the steer waits in the queue as
  // `followupId`. A steer's `chat.message` echo carries `messageId` and
  // `turnId`. Envelope `sessionId`.
  | 'chat.steering'
  // The caller's kept messages of a session changed (S6): `items` in queue
  // order, as `chat.queue.list` answers. Envelope `sessionId`.
  | 'chat.queue.updated'
  // A `session.stop` was handled: how many of the caller's running agents of
  // the session it stopped and how many of their queued messages it dropped
  // (both 0: nothing of theirs had started yet). Envelope `sessionId`.
  | 'session.stopped'
  | 'agent.event'
  // Tool-call stream from the agent's executor — start / complete /
  // file_change / cli_tool_use payloads land here. Distinct subtype
  // so consumers can subscribe just to the stream without picking
  // up the generic agent.event bucket.
  | 'agent.action'
  // Per-iteration tick during a worker's reasoning loop. Surfaces so
  // chat/TUI UIs can show a "thinking …" indicator with a progress
  // count instead of a frozen spinner.
  | 'agent.iteration'
  // Emitted every ~20s while a worker sits in a legitimately-long wait, naming
  // WHAT it is waiting for (your approval / a child / a long tool) and for how
  // long. Purely informational — nothing is cancelled. Exists because all three
  // of those states look identical from outside: silence.
  | 'agent.blocked'
  // NOTE: `worker_spawned`, `worker_completed` and `pipeline_event` are NOT
  // gateway types and were never emitted as any. They belong to
  // `TurnEvent['type']`, and `mapTurnEventType` translates them
  // INTO `agent.spawned` / `agent.completed` / `pipeline.event` — so declaring
  // them here described a producer that by construction cannot exist. Same for
  // `status_update`, `typing`, `message` and `approval_required` below. All
  // found by the generated event matrix (`npm run catalog`).
  // Pipeline + team
  | 'pipeline.event'
  | 'team.started'
  | 'team.completed'
  // Swarm (Phase 1 + Phase 2)
  | 'swarm.node_spawned'
  | 'swarm.node_completed'
  // NOTE: there is no `swarm.node_status`. It was declared here and documented
  // in three places as an intermediate progress update, and nothing ever
  // emitted one — the generated event matrix (`npm run catalog`) is what
  // surfaced that. Retired rather than given a producer: nothing renders it
  // either, so writing one would be building a feature to satisfy a type. A
  // live worker's progress already travels as `agent.iteration` and
  // `agent.blocked`. Add the member back with its producer if that changes.
  | 'swarm.budget_warning'
  | 'swarm.call_graph_cycle_blocked'
  // Persona narration — derived from swarm.node_spawned / completed,
  // rendered through the active persona's narration_templates. Carries
  // a one-line `text` payload like "Octipus dispatches a research arm.".
  | 'swarm.narration'
  // Chat
  | 'chat.response'
  // A user-stamped chat line that is not a turn's reply: a steered message
  // (`injected: true`), a side question's answer (`sideChannel: true`), or an
  // in-app proactive delivery (`proactive: true`, `webChatChannel.sendToUser`).
  | 'chat.message'
  // Streamed slice of the root agent's reply text; the full text follows as chat.response.
  | 'chat.delta'
  // A chat.send turn that failed: every tab of the user showing the session
  // stops its spinner and shows the error.
  | 'chat.error'
  // The user row of a turn with a `turnId` is stored (`chat.send`,
  // `POST /api/chat`): payload `{ messageId, turnId }`, so the client knows its
  // message by its row.
  | 'chat.sent'
  // A message took the place of an earlier one (`chat.send` with `replaces`):
  // payload `{ messageId, turnId? }`. That message and everything after it left
  // the conversation; every tab drops them, but for the message of `turnId`.
  | 'chat.rewound'
  // Approval / permission flows
  | 'agent.approval_required'
  // A root-agent approval left the pending list (answered, timed out,
  // expired); every tab drops its prompt.
  | 'approval.resolved'
  | 'rootAgent.status'
  | 'permission.request'
  | 'permission.resolved'
  // Document processing (the documents queue), stamped with the uploader.
  | 'document.enqueued'
  | 'document.processing'
  | 'document.completed'
  | 'document.failed'
  // A local model install's progress (hwfit), stamped with who started it.
  | 'model.install_progress'
  // A spoken narration line for the connection(s) that put the session into
  // voice mode (`voice.set`) — never the user's other connections.
  | 'voice.speak'
  // Session. `session.cleared` was declared here with no producer and no
  // consumer, and is retired for the same reason as `swarm.node_status` above.
  | 'session.compaction_stalled'
  // Authoritative per-session usage, published at the end of every root turn:
  // token/cost totals straight from the cost log (so child agents are counted,
  // which a client summing the agent.completed events it happened to see is
  // not), plus how full the last prompt left the context window.
  | 'session.stats'
  // A session's work plan was saved (agent, /plan-feedback, the web's
  // feedback): payload `{ revision }`, envelope `sessionId`. Clients refresh
  // their plan summary on it instead of polling (`saveWorkPlan`).
  | 'session.plan_updated'
  // A finished turn's answer now carries the offer to distil it into a skill
  // (docs/SESSION-LEARNING.md): payload `{ messageId }`, envelope `sessionId`.
  // Published after the answer, once the run's records were read; the web
  // chat reads the offer on it (`GET /api/sessions/:id/distill-nudge`).
  | 'session.skill_nudge'
  // Audit (catch-all for connection-manager audit signals — payload carries
  // the specific audit event name in `originalType`).
  | 'audit'
  // Extensions (user-authored)
  | 'extension.notify'
  // Live Artifacts (Phase 8)
  | 'artifact.data_updated'
  | 'artifact.version_updated'
  | 'artifact.source_error'
  // Rooms (coworking §6.6): delivered to the resource `room:<id>` only.
  | 'room.message'
  | 'room.turn'
  | 'room.presence'
  | 'room.typing'
  | 'room.read'
  | 'room.removed'
  // A member of another install was mentioned (`@~name@fp8`) in a room
  // (federation §7.4): to that member's own connections — its virtual
  // connections on the peer link — never a local notification.
  | 'room.mention'
  // Who is online in a space, and where (a room only when the recipient may
  // enter it, I3): to the resource `space:<id>`, one view per recipient.
  | 'space.presence'
  // A task of a space changed (coworking §9.3): ids only, to `space:<id>`.
  | 'task.changed'
  // One of the user's personal to-dos changed (created, edited, completed,
  // deleted; by the user, an agent or a repeat): payload `{ taskId }`, to the
  // owner's connections. The to-do list refetches on it (core/tasks/live.ts).
  | 'tasks.changed'
  // Published only by the gateway's own tests, as a synthetic type to drive
  // subscription and replay. It shows up in the generated catalog's
  // never-published list because that scan deliberately excludes test files —
  // tests describe the code, they are not it — so this is the one entry there
  // with a good reason.
  | 'test.event';
  // NOTE: no `| 'error'`. That is a `ServerMessage` type (see below), sent
  // directly to one connection by the message handler, never an event on the
  // bus. Declaring it here described a second, parallel error channel that has
  // never existed.

/**
 * The event types that may travel without a user, each with the reason. Every
 * other event names the user it belongs to, and the hub delivers it to that
 * user's connections only, whatever their trust level. None of these reach a
 * client through the user rule: they stay on the internal bus, or go to a
 * resource (`artifact:<id>`) through `GatewayHub.publishToResource`.
 */
export const GLOBAL_EVENT_TYPES = {
  audit:
    'Connection-manager audit signals. Pre-auth ones (rejected or failed connections) have no user yet. Internal bus only, never sent to a client.',
  'extension.notify':
    'Host extensions are files the operator installs (~/.octipus/extensions); there is no installing user. Internal bus only (other extensions), never sent to a client.',
  'artifact.data_updated':
    'Belongs to an artifact, not a user: sent to the resource artifact:<id> only, to connections that passed the artifact access check.',
  'artifact.version_updated':
    'Belongs to an artifact, not a user: sent to the resource artifact:<id> only, to connections that passed the artifact access check.',
  'artifact.source_error':
    'Belongs to an artifact, not a user: sent to the resource artifact:<id> only, to connections that passed the artifact access check.',
  'room.message':
    'Belongs to a room, not a user: sent to the resource room:<id> only, to connections whose room.subscribe passed roomAccess.',
  'room.turn':
    'Belongs to a room, not a user: sent to the resource room:<id> only, to connections whose room.subscribe passed roomAccess.',
  'room.presence':
    'Belongs to a room, not a user: sent to the resource room:<id> only, to connections whose room.subscribe passed roomAccess.',
  'room.typing':
    'Belongs to a room, not a user: sent to the resource room:<id> only, to connections whose room.subscribe passed roomAccess.',
  'room.read':
    'Belongs to a room, not a user: sent to the resource room:<id> only, to connections whose room.subscribe passed roomAccess.',
  'room.removed':
    'Sent once, directly, to a connection whose room subscription was just pruned (it lost access); never broadcast.',
  'space.presence':
    'Belongs to a space, not a user: sent to connections in the resource space:<id> (space.subscribe passed the membership check), each with its own view.',
  'task.changed':
    'Belongs to a space, not a user: sent to connections in the resource space:<id> (space.subscribe passed the membership check); ids only, the board refetches through the space door.',
} as const satisfies Partial<Record<GatewayEventType, string>>;

export type GlobalEventType = keyof typeof GLOBAL_EVENT_TYPES;
export type UserEventType = Exclude<GatewayEventType, GlobalEventType>;

export function isGlobalEventType(type: string): type is GlobalEventType {
  return Object.hasOwn(GLOBAL_EVENT_TYPES, type);
}

interface GatewayEventBase {
  id: string;
  source: string;
  sessionId?: string;
  timestamp: number;
  payload: unknown;
}

/** An event that belongs to one user and is delivered to that user only. */
export interface UserGatewayEvent extends GatewayEventBase {
  type: UserEventType;
  userId: string;
}

/** One of `GLOBAL_EVENT_TYPES`: may carry no user, never delivered by user. */
export interface GlobalGatewayEvent extends GatewayEventBase {
  type: GlobalEventType;
  userId?: string;
}

export type GatewayEvent = UserGatewayEvent | GlobalGatewayEvent;

// ── Client → Gateway Messages ─────────────────────────────────────

export const AuthMessageSchema = z.object({
  type: z.literal('auth'),
  method: z.enum(['session_token', 'api_key', 'artifact_token']),
  credentials: z.record(z.string(), z.unknown()),
  clientType: z.enum(['webchat', 'tui', 'channel', 'mobile', 'acp', 'agent']),
  clientVersion: z.string().optional(),
});

/**
 * A reference to a session-scoped workspace file the user attached to a turn,
 * so the agent operates on the file's current contents (edit-and-continue)
 * instead of a copy pasted into the
 * transcript. `version` is the version the UI last saw — a mismatch is surfaced
 * to the agent, not silently ignored.
 */
export const FileRefSchema = z.object({
  path: z.string().min(1).max(4096),
  version: z.string().max(128).optional(),
  protectionLevel: z.union([z.literal(1), z.literal(2), z.literal(3), z.literal(4)]).optional(),
});

/**
 * An answer sent from a view's Button (docs/plans/inline-ui-views-spec.md §4).
 * The shape only: names, ids, the context keys and the sizes are checked
 * against the stored view by `validateViewAction` / `validateViewData`, which
 * say what is wrong. Values are JSON: `context` the event's context resolved
 * at the click, `data` the data model then (stored as the block's state).
 */
export const InlineUiActionSchema = z.object({
  blockId: z.string().uuid(),
  name: z.string().min(1).max(64),
  componentId: z.string().min(1).max(64),
  context: z.record(z.string(), z.unknown()),
  data: z.record(z.string(), z.unknown()).optional(),
}).strict();

/**
 * Client outcomes of interactive answers, sent with the user's next message
 * (spec §5.6): enums and numbers only — no text produced by generated code
 * ever reaches the model. Ids are checked against the session server-side.
 */
export const InlineUiSendSchema = z.object({
  reports: z.array(z.object({
    id: z.string().uuid(),
    outcome: z.enum(INLINE_UI_OUTCOMES),
    errorClass: z.enum(INLINE_UI_ERROR_CLASSES).optional(),
    line: z.number().int().min(0).max(1_000_000).optional(),
  })).max(INLINE_UI_LIMITS.reportsPerMessage).optional(),
  /** The message was sent from an interactive answer's suggestion. */
  provenance: z.object({ inlineUiId: z.string().uuid() }).optional(),
  /**
   * The message answers a view (docs/plans/inline-ui-views-spec.md §4): a
   * Button's event. Checked against the stored view server-side
   * (`resolveInlineUiTurnNotes`); a send whose action fails a check is refused.
   */
  action: InlineUiActionSchema.optional(),
});

/**
 * How a `chat.send` / `chat.steer` reaches a session whose turn may be running
 * (docs/plans/orchestration-gaps-2026-11.md §3). The server answers every send
 * with `chat.delivery`, naming what it did.
 *
 * - `auto` (default): steer the running root when it takes guidance mid-turn
 *   and the message is plain text; otherwise queue it as the next turn.
 * - `queue`: always its own turn, after the running one and those queued.
 * - `steer`: only into the running turn; refused when nothing running takes it.
 *   Sent while your own turn is still starting, it is kept and joins that turn
 *   once it runs, as `auto` does (`parked`), or runs as its own turn if it cannot.
 * - `restart`: stop the running turn and run this message next, ahead of the
 *   turns already queued.
 */
export const SEND_MODES = ['auto', 'queue', 'steer', 'restart'] as const;
export type SendMode = (typeof SEND_MODES)[number];
export const SendModeSchema = z.enum(SEND_MODES);

export const ChatSendSchema = z.object({
  type: z.literal('chat.send'),
  sessionId: z.string().uuid(),
  content: z.string().min(1).max(CHAT_MESSAGE_MAX_CHARS),
  /**
   * Workspace a NEW session is created in (one the user owns); defaults to
   * the connection's workspace. An existing session keeps its own.
   */
  workspaceId: z.string().uuid().optional(),
  projectPath: z.string().optional(),
  /**
   * Small files inline, base64. They share the frame with everything else, so
   * each is held to the default `gateway.maxFrameBytes`; clients upload larger
   * files over REST (`POST /sessions/:id/attachments`) and send `fileRefs`.
   */
  attachments: z.array(z.object({
    name: z.string().min(1).max(255),
    mimeType: z.string().min(1).max(128),
    data: z.string().min(1).max(CHAT_INLINE_ATTACHMENT_MAX_CHARS),
    protectionLevel: z.union([z.literal(1), z.literal(2), z.literal(3), z.literal(4)]).optional(),
  })).max(10).optional(),
  /** Session files to inline (current version) into this turn's context. */
  fileRefs: z.array(FileRefSchema).max(10).optional(),
  /**
   * The reply to this message will be read aloud (a live voice conversation,
   * the mobile voice screen): the turn answers the way it would be said.
   */
  spoken: z.boolean().optional(),
  /** Chat/work split (Thread 3): force the deliverable mode for this message. */
  outputMode: z.enum(['inline', 'file']).optional(),
  /**
   * What this client can render beyond text. `inline_ui`: interactive answers
   * (docs/plans/inline-ui-spec.md D14) — the root agent is told it can write
   * them only when the client says so. `skill_nudge`: the offer to distil a
   * finished run into a skill (docs/SESSION-LEARNING.md) — made only to a
   * client that can show it.
   */
  renders: z.array(z.enum(['inline_ui', DISTILL_NUDGE_RENDER])).max(4).optional(),
  /** Interactive answers: what happened to them in this client since the last message (G3), and where this message came from. */
  inlineUi: InlineUiSendSchema.optional(),
  /** What to do when a turn is running (`SEND_MODES`); `auto` when omitted. */
  mode: SendModeSchema.optional(),
  /**
   * The client's own id for this turn, echoed on `chat.sent` once its
   * message is stored and on what ends it — its `chat.response` and
   * `chat.error` payloads, its `chat.delivery`, and the `error` frames this
   * send gets (with `sessionId`) — so a client can tell
   * the answer it waits for from the late answer of a turn it already gave
   * up on (stopped, disconnected).
   */
  turnId: z.string().min(1).max(64).optional(),
  /**
   * The user's own earlier message this one takes the place of (edit and
   * resend). A running turn is stopped, that message and everything after it
   * leave the conversation (`chat.rewound`), and this one runs as a normal
   * turn; `mode` is ignored. `chat.delivery` refuses a message that cannot be
   * replaced, and then nothing has changed.
   */
  replaces: z.string().uuid().optional(),
});

export const CommandSchema = z.object({
  type: z.literal('command'),
  name: z.string().min(1).max(50),
  args: z.record(z.string(), z.string()).optional(),
  /** Session to run against. The connection adopts it, so a client can resume a session before its first chat.send. */
  sessionId: z.string().uuid().optional(),
});

/** A resource a connection can subscribe to, e.g. `artifact:<uuid>`. */
const ResourceSchema = z.string().regex(/^[a-z]+:[A-Za-z0-9_-]{1,128}$/, 'resource must look like <kind>:<id>');

/**
 * `patterns` are event-type patterns over the connection's own events.
 * `resources` ask for a resource's events; each is access-checked and answered
 * with `subscribed` or a `FORBIDDEN` error.
 */
export const SubscribeSchema = z.object({
  type: z.literal('subscribe'),
  patterns: z.array(z.string().min(1).max(100)).max(50).optional(),
  resources: z.array(ResourceSchema).max(50).optional(),
}).refine(m => (m.patterns?.length ?? 0) + (m.resources?.length ?? 0) > 0, {
  message: 'subscribe needs at least one pattern or resource',
});

export const UnsubscribeSchema = z.object({
  type: z.literal('unsubscribe'),
  patterns: z.array(z.string().min(1).max(100)).max(50).optional(),
  resources: z.array(ResourceSchema).max(50).optional(),
}).refine(m => (m.patterns?.length ?? 0) + (m.resources?.length ?? 0) > 0, {
  message: 'unsubscribe needs at least one pattern or resource',
});

export const PermissionRespondSchema = z.object({
  type: z.literal('permission.respond'),
  requestId: z.string(),
  approved: z.boolean(),
  resolution: z.string().optional(),
});

export const ApprovalRespondSchema = z.object({
  type: z.literal('approval.respond'),
  requestId: z.string(),
  response: z.string(),
  approved: z.boolean(),
});

export const AgentStopSchema = z.object({
  type: z.literal('agent.stop'),
  agentId: z.string(),
});

/**
 * Stop the caller's turn in ONE session: their running agents in it and their
 * messages queued behind it — never their agents in other sessions (that is
 * the `/abort` command). For a client that has not learnt the turn's root
 * agent yet (Esc right after sending). Answered with a `session.stopped` event.
 */
export const SessionStopSchema = z.object({
  type: z.literal('session.stop'),
  sessionId: z.string().uuid(),
});

/**
 * `chat.interject` — a non-blocking side-channel message sent while
 * the session already has an active root agent turn running.
 *
 * Distinct from `chat.send`:
 *   - `chat.send` is the canonical user input; substantive turns
 *     queue on a per-session basis.
 *   - `chat.interject` is a quick aside the user wants answered
 *     WITHOUT cancelling the in-flight task. The handler routes
 *     directly to the persona-tagged direct-response path, so the
 *     answer comes back with persona attribution ("Octipus — side
 *     question: …") in parallel with the swarm.
 *
 * Foundation for option (b) from the plan's B.3. The plumbing for
 * the *running* root agent to *observe* interject events lands
 * later; for now an interject opens a parallel mini-conversation.
 */
export const ChatInterjectSchema = z.object({
  type: z.literal('chat.interject'),
  sessionId: z.string().uuid(),
  content: z.string().min(1).max(20_000),
  /** `/btw`: nothing is stored, and only this connection gets `chat.aside`. */
  aside: z.boolean().optional(),
});

/**
 * `chat.steer` — inject a user message into the SAME running root agent turn
 * so it changes course mid-flight, instead of spawning a concurrent turn.
 *
 * Distinct from `chat.interject` (a parallel side-question that does NOT touch
 * the running turn): a steer enters the live root agent's context at the next
 * iteration boundary via its steering queue. With `mode` omitted (`auto`), a
 * session with no running root that takes guidance mid-turn gets the message
 * as a normal `chat.send` (queued); `mode: 'steer'` refuses instead, unless
 * your own turn is still starting (then it is kept and joins it). It is a
 * text-only `chat.send` with the same `mode`; the answer is `chat.delivery`.
 */
export const ChatSteerSchema = z.object({
  type: z.literal('chat.steer'),
  sessionId: z.string().uuid(),
  content: z.string().min(1).max(20_000),
  mode: SendModeSchema.optional(),
});

export const PingSchema = z.object({
  type: z.literal('ping'),
});

// ── Queued messages (steering v2, S6) ──
// The caller's own messages waiting for a session's turn. The server keeps
// them in `session_followups`, so a restart neither loses nor repeats one.
// Each answer is a `chat.queue.result`; each change is also published as a
// `chat.queue.updated` event with the caller's list.

const QueueRequestIdSchema = z.string().min(1).max(64);

/** `chat.queue.list` — the caller's queued, running and interrupted messages. */
export const ChatQueueListSchema = z.object({
  type: z.literal('chat.queue.list'),
  sessionId: z.string().uuid(),
  requestId: QueueRequestIdSchema.optional(),
});

/**
 * `chat.queue.edit` — `hold` keeps a queued message from starting while it is
 * edited (about two minutes; it lapses with the old text), `save` replaces
 * its text and ends the hold, `release` ends the hold and keeps the text.
 */
export const ChatQueueEditSchema = z.object({
  type: z.literal('chat.queue.edit'),
  sessionId: z.string().uuid(),
  id: z.string().uuid(),
  action: z.enum(['hold', 'save', 'release']),
  content: z.string().min(1).max(CHAT_MESSAGE_MAX_CHARS).optional(),
  requestId: QueueRequestIdSchema.optional(),
});

/** `chat.queue.cancel` — drop one queued (or interrupted) message. */
export const ChatQueueCancelSchema = z.object({
  type: z.literal('chat.queue.cancel'),
  sessionId: z.string().uuid(),
  id: z.string().uuid(),
  requestId: QueueRequestIdSchema.optional(),
});

/** `chat.queue.reorder` — the named messages first, the others after them. */
export const ChatQueueReorderSchema = z.object({
  type: z.literal('chat.queue.reorder'),
  sessionId: z.string().uuid(),
  ids: z.array(z.string().uuid()).max(200),
  requestId: QueueRequestIdSchema.optional(),
});

/**
 * `chat.queue.promote` — steer a queued message into the running turn now.
 * Refused (it stays queued) with no running turn, for a command, or for a
 * message with files. `restart: true` is Stop & send: the message moves to
 * the front and the running turn stops, so it runs next (any message, files
 * and commands included); refused only when the running turn is another
 * member's.
 */
export const ChatQueuePromoteSchema = z.object({
  type: z.literal('chat.queue.promote'),
  sessionId: z.string().uuid(),
  id: z.string().uuid(),
  restart: z.boolean().optional(),
  requestId: QueueRequestIdSchema.optional(),
});

/**
 * `chat.steer.restart` — Stop & send for a steer the running turn has not
 * read yet (steering v2, S4 step 4). The turn stops; its unread steers go
 * back to the queue as at a turn's end, and this one (`turnId`, as its
 * `chat.send` carried) runs first. Answered with `chat.queue.result` (`op`
 * `chat.steer.restart`, `turnId`): `missing` when no turn runs, the agent
 * read it already or a CLI has it, `refused` for another member's turn or
 * one already stopping for another steer.
 */
export const ChatSteerRestartSchema = z.object({
  type: z.literal('chat.steer.restart'),
  sessionId: z.string().uuid(),
  turnId: z.string().min(1).max(64),
  requestId: QueueRequestIdSchema.optional(),
});

// ── Spaces and rooms (coworking §6.6) ──
// Every frame below is access-checked when it arrives: membership read from
// the database for subscribe, post, read and cancel (D5); the in-process
// membership version for typing.

const RoomIdSchema = z.string().uuid();

/** Join the space's presence (`space:<id>`); answered with `subscribed` and a `space.presence`. */
export const SpaceSubscribeSchema = z.object({
  type: z.literal('space.subscribe'),
  spaceId: z.string().uuid(),
});

/**
 * Receive the room's events (`room:<id>`). `afterMessageId` asks for the
 * posts missed since (catch-up after a reconnect, served from the messages
 * table): answered with `room.catchup`.
 */
export const RoomSubscribeSchema = z.object({
  type: z.literal('room.subscribe'),
  roomId: RoomIdSchema,
  afterMessageId: z.string().uuid().optional(),
});

export const RoomUnsubscribeSchema = z.object({
  type: z.literal('room.unsubscribe'),
  roomId: RoomIdSchema,
});

/**
 * Post in a room. `addressed` (the "Ask Octipus" toggle, or `@octipus` in
 * the text, or an `inlineUi.action`) queues a turn for the poster. `clientId` is echoed on the
 * resulting `room.message` so the client reconciles its optimistic copy.
 */
export const RoomPostSchema = z.object({
  type: z.literal('room.post'),
  roomId: RoomIdSchema,
  content: z.string().min(1).max(CHAT_MESSAGE_MAX_CHARS),
  addressed: z.boolean().optional(),
  clientId: z.string().min(1).max(64).optional(),
  /**
   * The post answers a view of the room (docs/plans/inline-ui-views-spec.md
   * §4): the member's own message, addressed to Octipus. Checked against the
   * room's stored view; a post whose action fails a check is refused.
   */
  inlineUi: z.object({ action: InlineUiActionSchema }).strict().optional(),
});

export const RoomReadSchema = z.object({
  type: z.literal('room.read'),
  roomId: RoomIdSchema,
  messageId: z.string().uuid(),
});

/** "I am typing" — clients send at most one per 3 s. */
export const RoomTypingSchema = z.object({
  type: z.literal('room.typing'),
  roomId: RoomIdSchema,
});

export const RoomCancelQueuedSchema = z.object({
  type: z.literal('room.cancel_queued'),
  roomId: RoomIdSchema,
  messageId: z.string().uuid(),
});

/**
 * `voice.set` — put a session into (or out of) voice mode for this
 * connection: the root agent's propose-then-confirm gate applies to the
 * user's turns in it, and its lifecycle is narrated to this connection as
 * `voice.speak`. Owner-checked like `chat.send`.
 */
export const VoiceSetSchema = z.object({
  type: z.literal('voice.set'),
  sessionId: z.string().uuid(),
  on: z.boolean(),
});

/**
 * `replay` — a reconnecting client asks for the events of one of its own
 * sessions published after `afterEventId`. Answered with a `replay` message;
 * without `afterEventId` the client has no watermark to resume from, so the
 * answer is `gap: true` with no events (it reloads from REST rather than
 * apply the whole buffer a second time).
 */
export const ReplaySchema = z.object({
  type: z.literal('replay'),
  sessionId: z.string().uuid(),
  afterEventId: z.string().min(1).max(64).optional(),
});

// ── Live documents (docs/plans/coworking-spec.md §7.3, S3) ─────────

/** A base64 Yjs update, state vector or awareness update. The frame cap bounds its size. */
const Base64Schema = z.string().max(64 * 1024 * 1024).regex(/^[A-Za-z0-9+/]*={0,2}$/, 'must be base64');

/**
 * `doc.join` — open a space note for live editing. A client that already
 * holds the note's document passes the `epoch` it was synced at and its
 * `stateVector`: with a matching epoch the answer is only what it lacks;
 * otherwise it is the whole document and the client discards its own.
 */
export const DocJoinSchema = z.object({
  type: z.literal('doc.join'),
  noteId: z.string().uuid(),
  epoch: z.string().min(1).max(64).optional(),
  stateVector: Base64Schema.optional(),
});

/** `doc.update` — a Yjs update to the note's document, made at `epoch`. */
export const DocUpdateSchema = z.object({
  type: z.literal('doc.update'),
  noteId: z.string().uuid(),
  epoch: z.string().min(1).max(64),
  update: Base64Schema.min(1),
});

/** `doc.awareness` — cursors and selections (a y-protocols awareness update). */
export const DocAwarenessSchema = z.object({
  type: z.literal('doc.awareness'),
  noteId: z.string().uuid(),
  update: Base64Schema.min(1),
});

/** `doc.leave` — stop editing the note. */
export const DocLeaveSchema = z.object({
  type: z.literal('doc.leave'),
  noteId: z.string().uuid(),
});

// ── Spaces on other installs (docs/plans/federation-spec.md §8.2) ──

/**
 * `remote.frame` — a gateway frame for a space this user joined on another
 * install: `remoteSpaceId` is the pointer row here (`remote_spaces.id`,
 * the caller's own), `frame` one of the types a visitor may send there
 * (`GATEWAY_FRAME_ALLOWLIST`). It travels on the peer link with this
 * connection's id as `conn`; the host's answers come back as
 * `remote.event` to this connection only.
 */
export const RemoteFrameSchema = z.object({
  type: z.literal('remote.frame'),
  remoteSpaceId: z.string().uuid(),
  frame: z.object({
    type: z.enum([
      'room.subscribe', 'room.unsubscribe', 'room.post', 'room.typing', 'room.read',
      'space.subscribe', 'doc.join', 'doc.update', 'doc.awareness', 'doc.leave', 'ping',
    ]),
  }).passthrough(),
});

// Union of all client messages
export const ClientMessageSchema = z.discriminatedUnion('type', [
  AuthMessageSchema,
  ChatSendSchema,
  ChatInterjectSchema,
  ChatSteerSchema,
  ChatQueueListSchema,
  ChatQueueEditSchema,
  ChatQueueCancelSchema,
  ChatQueueReorderSchema,
  ChatQueuePromoteSchema,
  ChatSteerRestartSchema,
  CommandSchema,
  SubscribeSchema,
  UnsubscribeSchema,
  PermissionRespondSchema,
  ApprovalRespondSchema,
  AgentStopSchema,
  SessionStopSchema,
  PingSchema,
  VoiceSetSchema,
  ReplaySchema,
  SpaceSubscribeSchema,
  RoomSubscribeSchema,
  RoomUnsubscribeSchema,
  RoomPostSchema,
  RoomReadSchema,
  RoomTypingSchema,
  RoomCancelQueuedSchema,
  DocJoinSchema,
  DocUpdateSchema,
  DocAwarenessSchema,
  DocLeaveSchema,
  RemoteFrameSchema,
]);

export type AuthMessage = z.infer<typeof AuthMessageSchema>;
export type ChatSendMessage = z.infer<typeof ChatSendSchema>;
export type CommandMessage = z.infer<typeof CommandSchema>;
export type ClientMessage = z.infer<typeof ClientMessageSchema>;

// ── Gateway → Client Messages ─────────────────────────────────────

export interface AuthOkMessage {
  type: 'auth_ok';
  connectionId: string;
  sessionId?: string;
  userId: string;
  capabilities: string[];
  serverTime: string;
  serverTimezone: string;
  /** The largest frame the server accepts (`gateway.maxFrameBytes`). */
  maxFrameBytes?: number;
}

export interface AuthErrorMessage {
  type: 'auth_error';
  reason: string;
}

export interface EventMessage {
  type: 'event';
  event: GatewayEvent;
}

export interface CommandResultMessage {
  type: 'command.result';
  name: string;
  result: unknown;
  error?: string;
  /** Structured payload for clients that render more than text (session lists, transcripts). */
  data?: unknown;
}

export interface ErrorMessage {
  type: 'error';
  code: string;
  message: string;
  /** Set when the error answers a `chat.send`: its session, and its `turnId` when it carried one. */
  sessionId?: string;
  turnId?: string;
}

export interface PongMessage {
  type: 'pong';
  serverTime: string;
}

/** Acknowledges the resources of a `subscribe` that passed the access check. */
export interface SubscribedMessage {
  type: 'subscribed';
  resources: string[];
}

export interface EventsDroppedMessage {
  type: 'events_dropped';
  count: number;
  reason: string;
}

/** An open permission request, as `permission.request` carries it. */
export interface PendingPermission {
  requestId: string;
  toolId: string;
  action: string;
  toolName: string;
  args: Record<string, unknown>;
  sessionId?: string;
  /** The session's workspace; left out when the user cannot open it. */
  workspaceId?: string;
  workspaceName?: string;
}

/** An open root-agent approval, as `agent.approval_required` carries it. */
/** What an approval of kind `secret` asks for. The value never travels here: see `POST /api/chat/approvals/{id}/secret`. */
export interface SecretRequest {
  name: string;
  reason: string;
  /** The vault has an entry of this name; its value is replaced. */
  replaces: boolean;
  /** Only public connection settings cross the gateway. */
  loginOrigin?: string | null;
  existingOrigin?: string;
  /** The API that the agent wants to call with it (validated by the server). */
  connection: { id: string; origin: string; pathPrefix: string; methods: string[]; auth?: import('./api-connection').ApiConnectionConfig['auth'] } | null;
}

export interface PendingApproval {
  kind?: 'gate' | 'question' | 'secret';
  secret?: SecretRequest;
  requestId: string;
  sessionId: string;
  summary: string;
  question: string;
  options?: string[];
  /** The session's workspace; left out when the user cannot open it. */
  workspaceId?: string;
  workspaceName?: string;
}

/**
 * The connection's user's open permission requests and root-agent approvals.
 * Sent after every `subscribe` of a user connection (live events raised while
 * it was read follow it), and again after a `permission.respond` that found
 * the request already answered. Authoritative: a client replaces its list.
 */
export interface PermissionPendingMessage {
  type: 'permission.pending';
  requests: PendingPermission[];
  approvals: PendingApproval[];
}

/**
 * Answer to `replay`. `gap` is true when `afterEventId` is missing or no
 * longer in the buffer (the session was evicted, or more events passed than
 * are kept): the client cannot catch up from `events` alone and reloads from
 * REST.
 */
export interface ReplayMessage {
  type: 'replay';
  sessionId: string;
  events: GatewayEvent[];
  gap: boolean;
}

/** Answer to `room.subscribe` with `afterMessageId`: the room's posts since, oldest first. */
export interface RoomCatchupMessage {
  type: 'room.catchup';
  roomId: string;
  messages: unknown[];
  /** More posts follow; page with the last id. */
  hasMore: boolean;
}

/**
 * What became of a `chat.send` / `chat.steer`, sent to the sending connection
 * as soon as the server has decided (before a queued turn runs):
 *
 * - `steered`: injected into the running turn (also published as an
 *   `injected` `chat.message`);
 * - `queued`: runs as its own turn; `ahead` turns (running or waiting) go
 *   first, 0 = it starts now;
 * - `restarted`: the running turn was stopped and this message runs next;
 * - `refused`: nothing was delivered or stored, `reason` says why.
 *
 * A queued turn that `/stop` later drops ends with a `chat.error` whose
 * payload has `cancelled: true`.
 */
export type SendOutcome = 'steered' | 'queued' | 'restarted' | 'refused';
/**
 * An element the user picked in the browser extension, sent to their web app
 * tabs. Page content: the app shows it, and the user decides whether to use it.
 */
export interface BrowserElementMessage {
  type: 'browser.element';
  url: string;
  title: string;
  selector: string;
  html: string;
  styles: string;
  /** `data:image/png;base64,…` of the element's visible part. */
  screenshot?: string;
}

/** The answer to a `chat.interject` with `aside`; a refusal is its answer. */
export interface ChatAsideMessage {
  type: 'chat.aside';
  sessionId: string;
  question: string;
  answer: string;
}

export interface ChatDeliveryMessage {
  type: 'chat.delivery';
  sessionId: string;
  mode: SendMode;
  outcome: SendOutcome;
  /** Set for `queued`: turns that run before this one (0 = starts now). */
  ahead?: number;
  /**
   * Why a `refused` was refused, or why `auto`/`restart` queued instead. On
   * `steered`: the turn ended as it took the message, which may be unread.
   */
  reason?: string;
  /** The send's `turnId`, when it carried one. */
  turnId?: string;
  /** The message is a command (`/status`): answered at once, next to a turn that runs. */
  control?: boolean;
  /** Set for `queued` when the server keeps it: its id for `chat.queue.*`. */
  followupId?: string;
  /**
   * Set for `queued` (`auto` or `steer`) while the sender's own turn is still starting:
   * the kept message joins that turn as a steer once it runs (an `injected`
   * `chat.message` with `promoted: true`), or runs as its own turn if it ends first.
   */
  parked?: boolean;
  /**
   * A second `queued` for a parked message the running turn refused once it
   * ran (`reason` says why): it runs as its own turn, and changes nothing
   * else of the sender's activity.
   */
  unparked?: boolean;
}

/** A message waiting for its session's turn, as `chat.queue.*` lists it. */
export interface QueuedChatMessage {
  id: string;
  content: string;
  /** `interrupted`: it was running when the server restarted; never rerun. */
  status: 'pending' | 'dispatching' | 'interrupted';
  position: number;
  mode: string;
  hasFiles: boolean;
  createdAt: string;
  turnId?: string;
  /** Set while an edit holds it: it does not start before then. */
  heldUntil?: string;
}

/**
 * Answer to a `chat.queue.*` frame. `dispatched`: it already went out and
 * nothing changed; `missing`: not the caller's, or gone; `refused`: a promote
 * that could not steer, with `reason`.
 */
export interface ChatQueueResultMessage {
  type: 'chat.queue.result';
  op: string;
  sessionId: string;
  id?: string;
  /** `chat.steer.restart`: the steer named. */
  turnId?: string;
  result: 'done' | 'dispatched' | 'missing' | 'refused';
  reason?: string;
  requestId?: string;
  /** `chat.queue.list`: in queue order. */
  items?: QueuedChatMessage[];
}

/** Answer to a `room.post`: stored (and queued when addressed). */
export interface RoomPostedMessage {
  type: 'room.posted';
  roomId: string;
  messageId: string;
  clientId?: string;
  /** Set when the post queued a turn: its position (0 = runs next). */
  queuedPosition?: number;
  /** Set when the post was addressed but no turn was queued, with why. */
  notQueued?: string;
  /** Set while a turn runs (steering S11b): `steered` went into the poster's running turn, `context` reached it as a note. */
  delivery?: 'steered' | 'context';
  /** A room command's answer (`/status`, `/stop`, …), for the poster only. */
  commandResult?: string;
}

// ── Live documents (S3) ──────────────────────────────────────────

/**
 * The note's document: everything (`state` is a full Yjs update) when the
 * client's epoch differs, else what its state vector lacks. `epoch` changes
 * whenever the server rebuilds the document from `notes.body`; a client
 * holding another epoch discards its document and re-seeds from `state`.
 */
export interface DocSyncMessage {
  type: 'doc.sync';
  noteId: string;
  epoch: string;
  state: string;
  /** The server's state vector: the client sends back what it has beyond it. */
  stateVector: string;
  /** The member may read but not edit (commenter, viewer, archived space). */
  readOnly: boolean;
  /** sha256 of the text as synced. */
  sha256: string;
  /** `spaces.noteMaxBytes`. */
  maxBytes: number;
}

export interface DocUpdateMessage {
  type: 'doc.update';
  noteId: string;
  epoch: string;
  update: string;
}

export interface DocAwarenessMessage {
  type: 'doc.awareness';
  noteId: string;
  update: string;
}

/** The note was saved (the "Saved" indicator). */
export interface DocSavedMessage {
  type: 'doc.saved';
  noteId: string;
  sha256: string;
  revisionId: string;
  savedAt: string;
}

/** The member's edit right changed (role change, space archived or unarchived). */
export interface DocStatusMessage {
  type: 'doc.status';
  noteId: string;
  readOnly: boolean;
}

/** The connection is no longer in the note's document. */
export interface DocClosedMessage {
  type: 'doc.closed';
  noteId: string;
  reason: 'access' | 'archived' | 'deleted';
}

export type DocErrorCode =
  | 'NOT_FOUND'
  | 'NOT_JOINED'
  | 'FORBIDDEN'
  | 'ARCHIVED'
  | 'RATE_LIMITED'
  | 'TOO_LARGE'
  | 'STALE_EPOCH'
  | 'INVALID_UPDATE';

/** A refused `doc.*` frame. Nothing of it was applied. */
export interface DocErrorMessage {
  type: 'doc.error';
  noteId: string;
  code: DocErrorCode;
  message: string;
}

/**
 * The agent's edit proposals for the note changed (§7.4): one was made or
 * updated, accepted, rejected or went stale. Sent to the note's `doc:<id>`
 * resource; `pending` is how many wait for a decision now.
 */
export interface DocProposalsMessage {
  type: 'doc.proposals';
  noteId: string;
  spaceId: string;
  pending: number;
}

export interface FileLeaseView {
  path: string;
  /** Null (with `holderName`) for a guest when the holder is not among the members of their rooms (S6). */
  holderUserId: string | null;
  holderName: string | null;
  holderKind: 'human' | 'agent';
  expiresAt: string;
}

/** The space's live file leases ("Ben is editing"), after every change, to the `space:<id>` resource. */
export interface FileLeasesMessage {
  type: 'file.leases';
  spaceId: string;
  leases: FileLeaseView[];
}

/**
 * A message the host of a space on another install sent to this
 * connection (federation §8.2): a gateway server message for the frames
 * this connection sent with `remote.frame`, or a link notice such as
 * `space.revoked`. Host content: shown, never stored here.
 */
export interface RemoteEventMessage {
  type: 'remote.event';
  remoteSpaceId: string;
  event: unknown;
}

/**
 * The link to the host of `remoteSpaceId` went down or came back (§8.2).
 * After `up`, the client re-issues its room subscriptions (with
 * `afterMessageId`, paging while `hasMore`) and its `doc.join`s (with its
 * epoch and state vector); this install re-issues `space.subscribe`.
 */
export interface RemoteLinkMessage {
  type: 'remote.link';
  remoteSpaceId: string;
  state: 'up' | 'down';
}

export type GatewayMessage =
  | AuthOkMessage
  | AuthErrorMessage
  | EventMessage
  | CommandResultMessage
  | ErrorMessage
  | PongMessage
  | SubscribedMessage
  | EventsDroppedMessage
  | PermissionPendingMessage
  | ReplayMessage
  | RoomCatchupMessage
  | RoomPostedMessage
  | ChatDeliveryMessage
  | BrowserElementMessage
  | ChatAsideMessage
  | ChatQueueResultMessage
  | DocSyncMessage
  | DocUpdateMessage
  | DocAwarenessMessage
  | DocSavedMessage
  | DocStatusMessage
  | DocClosedMessage
  | DocErrorMessage
  | DocProposalsMessage
  | FileLeasesMessage
  | RemoteEventMessage
  | RemoteLinkMessage;

// ── Protocol Version ──────────────────────────────────────────────

export const PROTOCOL_VERSION = '1.0';
export const SUPPORTED_VERSIONS = ['1.0'];

// ── Connection States ─────────────────────────────────────────────

export type ConnectionState = 'connecting' | 'authenticating' | 'active' | 'draining' | 'closed';

// ── Helpers ───────────────────────────────────────────────────────

/**
 * Validate a raw JSON message from a client.
 * Returns the parsed message or null if invalid.
 */
export function parseClientMessage(raw: string): { ok: true; message: ClientMessage } | { ok: false; error: string } {
  let json: unknown;
  try {
    json = JSON.parse(raw);
  } catch {
    return { ok: false, error: 'Invalid JSON' };
  }

  const result = ClientMessageSchema.safeParse(json);
  if (!result.success) {
    const firstError = result.error.issues[0];
    return { ok: false, error: `Invalid message: ${firstError?.path.join('.')} — ${firstError?.message}` };
  }

  return { ok: true, message: result.data };
}

/**
 * Check if an event type matches a subscription pattern.
 * Supports: exact match, prefix wildcard (e.g., "agent.*"), global wildcard ("*")
 */
export function matchesPattern(eventType: string, pattern: string): boolean {
  if (pattern === '*') return true;
  if (pattern === eventType) return true;
  if (pattern.endsWith('.*')) {
    const prefix = pattern.slice(0, -2);
    return eventType.startsWith(prefix + '.');
  }
  return false;
}
