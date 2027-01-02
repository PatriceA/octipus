'use client';

import { useCompanionPage } from '@/components/companion/open-page';
import '@/components/chat/session-presentation.css';
import { EnvironmentSelector } from '@/components/chat/environment-selector';
import { isStoredMessageId, reconcileChatMessages } from '../../../src/shared/chat-reconciliation';
import { CHAT_INBOX_RESOURCE, CHAT_MESSAGE_MAX_CHARS, EXTERNAL_CHANNEL_TYPES } from '../../../src/shared/chat-gateway';
import { SessionCost } from '@/components/chat/session-cost';
import { SkillUsage } from '@/components/skills/skill-usage';

import { Ellipsis, MessageSquareQuote, Paperclip, X } from 'lucide-react';
import { useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import Link from 'next/link';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { useRouter, useSearchParams } from 'next/navigation';
import type { ResolvedPersona } from '../../../src/shared/persona-types';
import { usePermissions } from '@/lib/permission-context';
import FileViewer from '@/components/chat/file-viewer';
import { SessionFiles } from '@/components/chat/session-files';
import ChangesTab from '@/components/chat/changes-tab';
import { selfChangesKey, useSelfChanges } from '@/components/chat/self-change-line';
import MessageTimeline, {
  type ChatMessageData,
  type MessageMetadata,
  type TrackedAgent,
} from '@/components/chat/message-timeline';
import { createSession } from '@/components/chat/create-session';
import { NewSessionDialog, type NewSessionOptions } from '@/components/chat/new-session-dialog';
import PromptInput, { type Attachment, type PromptInputHandle } from '@/components/chat/prompt-input';
import { QueuedMessages } from '@/components/chat/queued-messages';
import { type FollowUpDefault, type FollowUpMode, readFollowUpDefault, sendModeOf, SteerReceipts, type SteerState, writeFollowUpDefault } from '@/lib/follow-up';
import type { QueuedChatMessage } from '../../../src/shared/gateway-protocol';
import { type InlineUiBlockData, type InlineUiHost, InlineUiProvider, type InlineUiSendAction, refreshInlineUiBlock } from '@/components/chat/inline-ui/context';
import { inlineUiMarkerIds } from '../../../src/shared/inline-ui/fence';
import type { InlineUiReport } from '../../../src/shared/inline-ui/bridge';
import type { InlineUiViewAction } from '../../../src/shared/inline-ui/view';
import type { SessionInfo } from '@/components/chat/session-list';
import { SessionTools, type SessionTool } from '@/components/chat/session-tools';
import { useChatWindowHeader, useChatWindowVisible } from '@/components/desktop/chat-window-header';
import { PaneControl } from '@/components/desktop/pane-control';
import { randomId } from '@/lib/random-id';
import { attachmentOf, attachmentsText, type UserAttachment, userMessageView } from '../../../src/shared/user-attachments';
import { PaneNavigation } from '@/compat/next/pane-navigation';
import { launcherSessionsKey, launcherSessionsQuery, useLauncherSessions } from '@/components/desktop/launcher-sessions';
import MonitorPanel from '@/components/chat/monitor-panel';
import LearningPanel from '@/components/chat/learning-panel';
import { HandOver } from '@/components/chat/hand-over';
import { GuestLinksPanel, guestLinksKey, shownRowContent, useGuestLinks } from '@/components/chat/guest-links';
import DistillNudge from '@/components/chat/distill-nudge';
import { ScheduleProposal } from '@/components/chat/schedule-proposal';
import WorkPlanPanel from '@/components/chat/work-plan-panel';
import ContextPanel from '@/components/chat/context-panel';
import { ChatActivityDetails, ChatActivityStrip, type SessionActivity } from '@/components/chat/activity-strip';
import { deliveryActivity, responseActivity, updateActivity } from '@/components/chat/activity-state';
import { CLI_QUESTION_TOOL } from '../../../src/shared/cli-questions';
import { FreshConversation, useRestarting } from '@/components/chat/fresh-conversation';
import { GlobalPermissionBanner } from '@/components/global-permission-banner';
import { useVoiceRealtime } from '@/hooks/useVoiceRealtime';
import type { VoiceStatus } from '@/lib/types/voice';
import { fetchPersistedAgentEvents } from '@/hooks/useAgentEvents';
import { linkDraft } from '@/lib/prompt-link';
import { api, ApiError, getApiUrl } from '@/lib/api';
import { mediaFromAttachments, mediaFromResult } from '@/lib/turn-media';
import { mcpAppsFrom } from '../../../src/shared/mcp-apps';
import { useModuleOn, usePageOn } from '@/lib/modules';
import type { ClientMessage, GatewayEvent, GatewayMessage, WebGateway } from '@/lib/gateway';
import type { BrowserElementMessage } from '../../../src/shared/gateway-protocol';
import { useGateway, useGatewayMessages, useGatewayStatus } from '@/lib/gateway-context';
import { useWorkspace } from '@/lib/workspace-context';
import type { ToolInputPreview, ToolResultPreview } from '../../../src/shared/work-stream';
import SessionModelControlsPanel from '@/components/chat/session-model-controls';
import { useSessionValue } from '@/components/chat/use-session-value';
import { elementShot, elementText, PickedElementCard } from '@/components/chat/picked-element';
import { type SideAnswer, SideQuestionCard } from '@/components/chat/side-question';
import type { ResendMessage, TranscriptPosition } from '@/components/chat/message-timeline';
import type { AgentCompletionReason } from '../../../src/shared/agent-completion';

function isMonitorWake(role: string, content: string, trigger?: string): boolean {
  if (role !== 'user' || !content.startsWith('Monitor wake-up (')) return false;
  if (trigger) return trigger === 'monitor';
  // Older refused wakes and live messages may have no trigger. Require the
  // generated UUID header and the observation envelope in that case.
  return /^Monitor wake-up \([0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\)\./i.test(content)
    && content.includes('\n\n<untrusted_tool_result source="monitor observation">');
}

const EXTERNAL_CHANNELS: ReadonlySet<string> = new Set(EXTERNAL_CHANNEL_TYPES);

interface ToolCallInfo {
  id: string;
  name: string;
  argsSummary?: string;
  status?: string;
  durationMs?: number;
  resultPreview?: string;
  error?: string;
  /** Rich work-stream fields (Thread 1). */
  title?: string;
  input?: ToolInputPreview;
  result?: ToolResultPreview;
}

interface AgentHistoryCache {
  cursor: number;
  complete?: boolean;
  fetchedAt?: number;
  toolCalls: ToolCallInfo[];
  fileChanges: FileChange[];
}

export interface FileChange {
  path: string;
  action: string;
  agentId: string;
  agentRole: string;
  timestamp: string;
  content?: string;
  oldContent?: string;
}

// Per-session state
interface SessionState {
  previousCompanion?: boolean;
  protectionLevel?: number;
  messages: ChatMessageData[];
  trackedAgents: Map<string, TrackedAgent>;
  /** Cumulative wall-clock across all completed swarm nodes (ms). */
  fileChanges: FileChange[];
  /** The messages before the ones loaded; `null` when there are none, absent before the first load. */
  older?: { cursor: string; state: 'more' | 'loading' | 'failed' } | null;
}

/** A stored message as the history route sends it. */
interface HistoryRow {
  id: string;
  role: string;
  content: string;
  createdAt: string;
  metadata?: {
    kind?: string;
    trigger?: string;
    limit?: MessageMetadata['limit'];
    inlineUiProvenance?: { id: string };
    inlineUiAction?: Pick<InlineUiViewAction, 'blockId' | 'name' | 'context'>;
    attachments?: unknown; mcpApps?: unknown;
    /** A guest of a guest link wrote this message, and the owner sent it. */
    guest?: { name?: string };
  } | null;
}

/** `messages` is oldest first; `hasMore` says there are older ones before them. */
interface HistoryPage {
  previousCompanion?: boolean;
  protectionLevel?: number;
  messages: HistoryRow[];
  hasMore?: boolean;
}

/** The most messages the history route gives per page. */
const HISTORY_PAGE = 100;

const historyPath = (sessionId: string, before?: string) =>
  `/sessions/${sessionId}/messages?roles=user,assistant,system&page=true&limit=${HISTORY_PAGE}${before ? `&before=${before}` : ''}`;

/**
 * When an agent reaches a terminal state, no more tool results will arrive —
 * so any tool row still without a status must stop spinning. Mark them
 * 'completed' (outcome unknown) rather than leaving an eternal spinner (P1.5).
 */
function finalizePendingToolCalls(toolCalls: ToolCallInfo[]): ToolCallInfo[] {
  if (!toolCalls.some((tc) => !tc.status)) return toolCalls;
  return toolCalls.map((tc) => (tc.status ? tc : { ...tc, status: 'completed' }));
}

/** Merge an update without letting absent fields erase a richer prior record. */
function mergeToolCallRecord(base: ToolCallInfo, update: ToolCallInfo): ToolCallInfo {
  const definedUpdate = Object.fromEntries(
    Object.entries(update).filter(([, value]) => value !== undefined),
  ) as Partial<ToolCallInfo>;
  return { ...base, ...definedUpdate, id: update.id || base.id };
}

function upsertToolCall(toolCalls: ToolCallInfo[], incoming: ToolCallInfo): void {
  const index = toolCalls.findIndex((toolCall) => toolCall.id === incoming.id);
  if (index < 0) toolCalls.push(incoming);
  else toolCalls[index] = mergeToolCallRecord(toolCalls[index], incoming);
}

/** Durable history supplies coverage; live records supply the newest status. */
function mergeHistoricalAndLiveToolCalls(
  historical: ToolCallInfo[],
  live: ToolCallInfo[],
): ToolCallInfo[] {
  const merged = historical.map((toolCall) => ({ ...toolCall }));
  for (const toolCall of live) upsertToolCall(merged, toolCall);
  return merged;
}

const STORAGE_KEY_ACTIVE = 'chat_active_session';

/** A message's `media` field, absent (not `undefined`) when the turn made none. */
function withMedia(media: ChatMessageData['media']): Pick<ChatMessageData, 'media'> {
  return media ? { media } : {};
}

function welcomeMessage(): ChatMessageData {
  return {
    id: '0',
    role: 'system',
    content: 'What would you like to accomplish? Describe the outcome, and follow the plan and results here.',
    timestamp: new Date(),
  };
}

function historyMessage(m: HistoryRow): ChatMessageData {
  const content = shownRowContent(m);
  return {
    id: m.id,
    role: m.role as ChatMessageData['role'],
    content,
    timestamp: new Date(m.createdAt),
    ...(m.metadata?.kind === 'progress' && { activityOnly: true }),
    ...(m.metadata?.limit && { metadata: { limit: m.metadata.limit } }),
    ...(isMonitorWake(m.role, m.content, m.metadata?.trigger) && { monitorWake: true }),
    ...(m.metadata?.guest && { fromGuest: m.metadata.guest.name ?? 'Guest' }),
    // Sent from an interactive answer's suggestion: its chip.
    ...((m.metadata?.inlineUiProvenance || m.metadata?.inlineUiAction) && { fromInlineUi: true }),
    // An answer from a view's button: its values under the bubble.
    ...(m.metadata?.inlineUiAction && { inlineUiAction: m.metadata.inlineUiAction }),
    // The answer's images and speech (generate_image, speak).
    ...withMedia(mediaFromAttachments(m.metadata?.attachments)),
    apps: mcpAppsFrom(m.metadata?.mcpApps),
    // What the person attached: shown as files, not as text.
    ...(m.role === 'user' && userMessageView(content, m.metadata?.attachments)),
  };
}

/** The stored row of an answer that arrived in this tab, which only knows its event. */
async function storedAnswerId(sessionId: string, answer: ChatMessageData): Promise<string> {
  const { messages } = await api.get<HistoryPage>(historyPath(sessionId));
  const shown = new Date(answer.timestamp).getTime();
  const away = (row: HistoryRow) => Math.abs(new Date(row.createdAt).getTime() - shown);
  const [row] = messages.filter(m => m.role === answer.role && m.content === answer.content).sort((a, b) => away(a) - away(b));
  if (!row) throw new Error('This answer is not stored in the chat.');
  return row.id;
}

function newSessionState(): SessionState {
  return {
    messages: [welcomeMessage()],
    trackedAgents: new Map(),
    fileChanges: [],
  };
}

/** Timestamp (ms) of the most recent user message in a session, or 0. */
function latestUserMessageTime(messages: ChatMessageData[]): number {
  for (let i = messages.length - 1; i >= 0; i--) {
    if (messages[i].role === 'user') {
      return new Date(messages[i].timestamp).getTime();
    }
  }
  return 0;
}


const NO_QUEUE: QueuedChatMessage[] = [];
const NO_FILE_REFS: Array<{ path: string; version: string }> = [];
const NO_TRANSCRIPT_POSITIONS = new Map<string, TranscriptPosition>();
const chatInboxUsers = new WeakMap<WebGateway, number>();

export default function ChatPage() {
  const { activeWorkspace, isLoading: workspaceLoading } = useWorkspace();
  const remoteWorkspace = activeWorkspace?.kind === 'remote';
  const workspaceLoadingRef = useRef(workspaceLoading || remoteWorkspace);
  workspaceLoadingRef.current = workspaceLoading || remoteWorkspace;
  const headerSlot = useChatWindowHeader();
  const paneVisible = useChatWindowVisible();
  const workspaceId = activeWorkspace?.id ?? null;
  const router = useRouter();
  const openCompanionPage = useCompanionPage();
  const queryClient = useQueryClient();
  const list = useLauncherSessions(workspaceId, !remoteWorkspace);
  const isSidePane = !!useContext(PaneNavigation);
  const search = useSearchParams();
  const sessionParam = search.get('session');
  const newSessionParam = search.get('new');
  const requestedTool = search.get('tool');
  const linkPrompt = search.get('prompt');
  const linkSkill = search.get('skill');
  const linkRole = search.get('role');
  const linkMessage = search.get('message');
  const companionChat = useCompanionChat();
  const [toolSelection, setToolSelection] = useState<{ sessionId: string; tool: SessionTool } | null>(null);
  const toolsButton = useRef<HTMLButtonElement>(null);
  const toolsOpener = useRef<HTMLElement | null>(null);
  const reviewRequestRef = useRef<HTMLDivElement>(null);
  const reviewActiveRequest = useCallback(() => reviewRequestRef.current?.focus(), []);
  const [activityBySession, setActivityBySession] = useState<Record<string, SessionActivity>>({});
  const changeActivity = (id: string, change: (previous?: SessionActivity) => SessionActivity | undefined) => {
    setActivityBySession(previous => {
      const current = previous[id];
      const next = change(current);
      if (next === current) return previous;
      const activities = { ...previous };
      if (next) activities[id] = next;
      else delete activities[id];
      return activities;
    });
  };
  const companionSessionId = activeWorkspace?.kind === 'personal' ? companionChat.data?.supervisorSessionId : null;
  // The tab's one gateway connection, shared with the permission prompts and
  // the rest of the app (lib/gateway.ts).
  const gateway = useGateway();
  const { permissions, approvals } = usePermissions();
  const { data: companionPersona } = useQuery({
    queryKey: ['persona', 'me'],
    queryFn: () => api.get<Pick<ResolvedPersona, 'name' | 'appearance'>>('/persona'),
  });
  const gatewayStatus = useGatewayStatus();
  const connectionStatus: 'connected' | 'disconnected' | 'connecting' =
    gatewayStatus === 'connected' ? 'connected' : gatewayStatus === 'connecting' || gatewayStatus === 'idle' ? 'connecting' : 'disconnected';
  const [mounted, setMounted] = useState(false);
  const [sessions, setSessions] = useState<SessionInfo[]>([]);
  // Gateway request snapshots are user-wide. Link to a session only when
  // the workspace-scoped HTTP list has confirmed that it belongs here.
  const [knownSessionScope, setKnownSessionScope] = useState<{ workspaceId: string | null; ids: Set<string> }>();
  const [knownHistoryScope, setKnownHistoryScope] = useState<{ workspaceId: string | null; ids: Set<string> }>();
  const [sessionListError, setSessionListError] = useState<string | null>(null);
  const [positions, setTranscriptPositions] = useSessionValue('transcript-positions', null, NO_TRANSCRIPT_POSITIONS);
  useEffect(() => {
    if (positions === NO_TRANSCRIPT_POSITIONS) setTranscriptPositions(new Map());
  }, [positions, setTranscriptPositions]);
  const [historyErrors, setHistoryErrors] = useState<Record<string, string>>({});
  /** Sessions whose agents' durable history is still being paged in, a page per load. */
  const [historyBackfill, setHistoryBackfill] = useState<ReadonlySet<string>>(() => new Set());
  const appliedMessageLoadsRef = useRef(new Map<string, number>());
  const messageLoadsRef = useRef(new Map<string, number>());
  const historyInFlightRef = useRef(new Set<string>());
  const monitorHistoryRefreshRef = useRef(new Set<string>());
  const monitorHistoryTimersRef = useRef(new Map<string, ReturnType<typeof setTimeout>>());
  const historyPauseUntilRef = useRef(new Map<string, number>());
  const [selectedSessionId, setActiveSessionId] = useState<string | null>(newSessionParam === '1' ? null : sessionParam);
  const [selectionWorkspaceId, setSelectionWorkspaceId] = useState<string | null | undefined>();
  const switchingWorkspace = selectionWorkspaceId !== undefined && selectionWorkspaceId !== workspaceId;
  const activeSessionId = switchingWorkspace || remoteWorkspace ? null : selectedSessionId;
  // Guest links are for one's personal chats (E3); their guests' messages wait here.
  const guestLinks = useGuestLinks(activeWorkspace?.kind === 'shared' ? null : activeSessionId);
  const guestsWaiting = guestLinks.data?.messages.length ?? 0;
  const paneRoot = useRef<HTMLDivElement>(null);
  const activityRequests = useMemo(() => {
    const workspaceId = activeWorkspace?.id ?? null;
    const listed = knownSessionScope?.workspaceId === workspaceId ? knownSessionScope.ids : undefined;
    const confirmedHistory = knownHistoryScope?.workspaceId === workspaceId ? knownHistoryScope.ids : undefined;
    return [
      ...permissions.map(request => ({ sessionId: request.sessionId, input: request.skillId === CLI_QUESTION_TOOL })),
      ...approvals.map(request => ({ sessionId: request.sessionId, input: !!request.question })),
    ].filter(({ sessionId }) => sessionId && (listed?.has(sessionId)
      || (sessionId === activeSessionId && confirmedHistory?.has(sessionId))));
  }, [permissions, approvals, knownSessionScope, knownHistoryScope, activeSessionId, activeWorkspace?.id]);
  const selectionVersion = useRef(0);

  // The pane router has its own search parameters. Only intentional internal
  // selections write them back so an incoming launcher/browser link wins.
  function writeSession(id: string | null) {
    if (!isSidePane) {
      if (id) localStorage.setItem(STORAGE_KEY_ACTIVE, id);
      else localStorage.removeItem(STORAGE_KEY_ACTIVE);
    }
    const next = new URLSearchParams(search);
    next.delete('new');
    if (id) next.set('session', id);
    else next.delete('session');
    if (next.toString() !== search.toString()) router.replace(next.size ? `/chat?${next}` : '/chat');
  }

  function activateSession(id: string, write = false) {
    selectionVersion.current++;
    if (pendingResendRef.current && pendingResendRef.current.sid !== id) {
      // Its events are not followed here; the chat is read again when it opens.
      pendingResendRef.current.done('You left this chat while the message was being sent.');
      pendingResendRef.current = null;
    }
    setSelectionWorkspaceId(workspaceId);
    setActiveSessionId(id);
    setToolSelection(null);
    setIsLoading(false);
    unansweredSendRef.current = null;
    setStatusMessage(null);
    if (write) writeSession(id);
    else if (!isSidePane) localStorage.setItem(STORAGE_KEY_ACTIVE, id);
  }

  /** The open session, for callbacks registered once (the reconnect reload). */
  const activeSessionIdRef = useRef<string | null>(null);
  useEffect(() => { activeSessionIdRef.current = activeSessionId; }, [activeSessionId]);
  const [sessionStates, setSessionStates] = useState<Map<string, SessionState>>(new Map());
  /** The last element picked in the browser extension, until added or dismissed. */
  const [pickedElement, setPickedElement] = useState<BrowserElementMessage | null>(null);
  /** The last `/btw` of each session, until it is closed. */
  const [sideAnswers, setSideAnswers] = useState<Record<string, SideAnswer | undefined>>({});
  const [isLoading, setIsLoading] = useState(false);
  // Interactive answers (docs/plans/inline-ui-spec.md): blocks that arrived
  // in a reply while this page was open (they may start at once), what
  // happened to blocks since the last message (sent with the next one, per
  // session), and the composer for "Edit in composer".
  const liveInlineUiRef = useRef(new Set<string>());
  const inlineUiReportsRef = useRef(new Map<string, InlineUiReport[]>());
  const composerRef = useRef<PromptInputHandle>(null);
  const [realtimeMode, setRealtimeMode] = useState(false);
  // Real STT availability (whisper runs, or a cloud key is set) — the voice
  // feature disables itself when neither is present.
  const [voiceAvailable, setVoiceAvailable] = useState<boolean | null>(null);
  /** Why the voice conversation could not start (shown under the composer). */
  const [voiceStartError, setVoiceStartError] = useState<string | null>(null);
  const [statusMessage, setStatusMessage] = useState<string | null>(null);
  /** Per session, bumped when it answers or announces a distil offer: that session's offer is read again. */
  const [distillNudgeRefresh, setDistillNudgeRefresh] = useState<Record<string, number>>({});
  const refreshDistillNudge = (sessionId: string | undefined | null) => {
    if (sessionId) setDistillNudgeRefresh((prev) => ({ ...prev, [sessionId]: (prev[sessionId] ?? 0) + 1 }));
  };
  /**
   * Steering v2 (S7): each session's kept messages (`chat.queue.*`), the
   * ones the running turn could not take as a steer (id → why), and the
   * read receipts of this tab's steers.
   */
  const [queues, setQueues] = useState<Record<string, QueuedChatMessage[]>>({});
  const [cannotSteer, setCannotSteer] = useState<Record<string, Record<string, string>>>({});
  const steerReceiptsRef = useRef(new Map<string, SteerReceipts>());
  const receiptsOf = (sessionId: string) => {
    let receipts = steerReceiptsRef.current.get(sessionId);
    if (!receipts) steerReceiptsRef.current.set(sessionId, receipts = new SteerReceipts());
    return receipts;
  };
  /** Turns of this tab that were kept in the queue: they join the transcript when they start. */
  const keptTurnsRef = useRef(new Set<string>());
  /** Kept messages this tab asked to steer now: id → turnId, for their badge. */
  const promotedRef = useRef(new Map<string, string>());
  /** This tab's steers it asked to Stop & send (S4 step 4), by turnId. */
  const restartingRef = useRef(new Set<string>());
  /** Edits this tab saved, until answered: a late one goes back to the composer. */
  const savedEditsRef = useRef(new Map<string, string>());
  /** Kept messages this tab deleted: their cancellation is not an error. */
  const deletedQueuedRef = useRef(new Set<string>());
  /** Queued messages whose text is being changed in this tab, by id. */
  const queueDraftsRef = useRef(new Map<string, { sessionId: string; draft: string }>());
  /** The session this tab asked to stop: what it had not read comes back to the composer. */
  const stoppingRef = useRef<string | null>(null);
  const [followUp, setFollowUp] = useState<FollowUpDefault>(() => readFollowUpDefault(null));
  useEffect(() => { setFollowUp(readFollowUpDefault(activeSessionId)); }, [activeSessionId]);
  const changeFollowUp = useCallback((scope: 'device' | 'session', mode: FollowUpMode | null) => {
    writeFollowUpDefault(scope, activeSessionId, mode);
    setFollowUp(readFollowUpDefault(activeSessionId));
  }, [activeSessionId]);
  /** Root reply text streamed so far for one session/iteration; superseded by chat_response. */
  const [streaming, setStreaming] = useState<{ sessionId: string; iteration: number; text: string } | null>(null);
  // In-chat file view (Thread 2): the path currently open in the FileViewer.
  const [openFilePath, setOpenFilePath] = useSessionValue<string | null>('open-file', activeSessionId, null);
  // Edit-and-continue: files attached to the NEXT chat turn. The agent re-reads
  // each at send time and sees its current contents (no copy-paste). Deduped by
  // path so re-attaching just refreshes the version.
  const [attachedFiles, setAttachedFiles] = useSessionValue('file-refs', activeSessionId, NO_FILE_REFS);
  const attachFile = useCallback((ref: { path: string; version: string }) => {
    setAttachedFiles((prev) => [...prev.filter((f) => f.path !== ref.path), ref].slice(-10));
  }, [setAttachedFiles]);
  // Chat/work split (Thread 3): per-message deliverable override. 'auto' lets
  // the classifier/root agent decide; 'chat' forces inline; 'file' forces a
  // file deliverable. Sticky across messages until the user changes it.
  const [outputMode, setOutputMode] = useSessionValue<'auto' | 'chat' | 'file'>('output-mode', activeSessionId, 'auto');
  const [showNewSessionDialog, setShowNewSessionDialog] = useState(false);
  const choosingNewSession = useRef(false);
  choosingNewSession.current = showNewSessionDialog;
  const [pendingDraft, setPendingDraft] = useSessionValue<string | null>('pending-draft', null, null);
  const clearPendingDraft = useCallback((id: string) => {
    setPendingDraft(current => current === id ? null : current);
  }, [setPendingDraft]);
  const creatingSession = useRef(false);
  /** isLoading before the last send: a steered message joins a run, it doesn't start one. */
  const loadingBeforeSendRef = useRef(false);
  /** This tab's last send, until its turn is known to run or a command answered it. */
  const unansweredSendRef = useRef<string | null>(null);
  /** The sends over REST that have no answer yet: turn → session. */
  const restSendsRef = useRef(new Map<string, string>());
  /** Whether the session was at work before it, also with a turn another tab sent. */
  const busyBeforeSendRef = useRef(false);
  /**
   * The session of this tab's last `chat.send` until its `chat.delivery`
   * shows the server took it. A send refused before its turn starts gets an
   * `error` frame only (no `chat.error`); this is where it is reported.
   */
  const pendingSendRef = useRef<{ sid: string; turnId: string } | null>(null);
  /** The turns this tab sent whose message it already shows in full. */
  const ownTurnsRef = useRef(new Set<string>());
  /** The turns whose message is stored: turn → session. An edit of that message or an earlier one replaces them. */
  const storedTurnsRef = useRef(new Map<string, string>());
  /** The turns an edit replaced: their answer, when it still comes, is part of what left the chat. */
  const replacedTurnsRef = useRef(new Set<string>());
  /** An edited message sent in place of `message`, until the server took that one out or refused. */
  const pendingResendRef = useRef<{ sid: string; turnId: string; message: ChatMessageData; done: (refused?: string) => void } | null>(null);
  /** A view's answer in that send: told when the server refuses it, so the block says why and opens again. */
  const pendingActionRef = useRef<{ sid: string; refused: (message: string) => void } | null>(null);
  /** Sessions this tab created: the only ones an event may open while no session is. */
  const ownSessionsRef = useRef<Set<string>>(new Set());
  // Durable cursors avoid reloading every event for every agent on the 10s
  // session poll. Parsed history stays here so each new DB page is applied once.
  const agentHistoryCacheRef = useRef<Map<string, AgentHistoryCache>>(new Map());

  // Active session state
  const activeState = activeSessionId ? sessionStates.get(activeSessionId) : null;
  const destinationReady = !workspaceLoading && !switchingWorkspace && !!activeSessionId && (
    list.data?.sessions.some(session => session.id === activeSessionId)
    || (knownSessionScope?.workspaceId === workspaceId && knownSessionScope.ids.has(activeSessionId))
    || ownSessionsRef.current.has(activeSessionId)
    || (knownHistoryScope?.workspaceId === workspaceId && knownHistoryScope.ids.has(activeSessionId))
  );
  const destinationRef = useRef({ workspaceId, activeSessionId, paneVisible, destinationReady, revision: 0 });
  const previousDestination = destinationRef.current;
  destinationRef.current = { workspaceId, activeSessionId, paneVisible, destinationReady,
    revision: previousDestination.revision + (previousDestination.workspaceId !== workspaceId
      || previousDestination.activeSessionId !== activeSessionId || previousDestination.paneVisible !== paneVisible ? 1 : 0) };
  function visibleCurrentPane() {
    // The DOM check also covers a pane removed before its effects are cleaned up.
    return !!paneRoot.current?.isConnected && !paneRoot.current.closest('[data-desktop-pane][hidden]');
  }
  // The server lists a message until its turn ends; one that runs waits no more.
  const activeQueue = useMemo(() => {
    const kept = activeSessionId ? queues[activeSessionId] : undefined;
    return kept?.filter(item => item.status !== 'dispatching') ?? NO_QUEUE;
  }, [queues, activeSessionId]);
  // A kept message shows as its card above the composer until it starts.
  const messages = useMemo(() => {
    const all = activeState?.messages || [welcomeMessage()];
    const waiting = new Set(activeQueue.map(item => item.turnId).filter(Boolean));
    return waiting.size ? all.filter(m => !(m.role === 'user' && m.turnId && waiting.has(m.turnId))) : all;
  }, [activeState?.messages, activeQueue]);
  const activityUpdates = useMemo(() => activeState?.messages.filter(message =>
    message.activityOnly || message.role === 'narration'
  ) ?? [], [activeState?.messages]);
  const trackedAgents = activeState?.trackedAgents || new Map();

  // Update a session's state
  const updateSessionState = useCallback((sessionId: string, updater: (prev: SessionState) => SessionState) => {
    setSessionStates(prev => {
      const next = new Map(prev);
      const current = next.get(sessionId) || newSessionState();
      next.set(sessionId, updater(current));
      return next;
    });
  }, []);

  /** How this tab's messages of `turnIds` stand as steers (their badge). */
  const setSteerState = useCallback((sessionId: string, turnIds: string[], state: SteerState | undefined) => {
    if (!turnIds.length) return;
    updateSessionState(sessionId, prev => ({ ...prev, messages: prev.messages.map(message =>
      message.role === 'user' && message.steerTurn && turnIds.includes(message.steerTurn) ? { ...message, steer: state } : message) }));
  }, [updateSessionState]);
  /** Stop & send (S4 step 4) per steer: a CLI took it (`handed`), or a stop for it is asked (`stopping`). */
  const markSteers = useCallback((sessionId: string, turnIds: string[], patch: Pick<ChatMessageData, 'steerHanded' | 'steerStopping'>) => {
    if (!turnIds.length) return;
    updateSessionState(sessionId, prev => ({ ...prev, messages: prev.messages.map(message =>
      message.role === 'user' && message.steerTurn && turnIds.includes(message.steerTurn) ? { ...message, ...patch } : message) }));
  }, [updateSessionState]);

  /** Says in a chat why something asked for there did not happen. */
  const noteInChat = useCallback((sessionId: string, content: string) => {
    updateSessionState(sessionId, prev => ({ ...prev, messages: [...prev.messages, {
      id: `refused-${Date.now()}`, role: 'system', content, timestamp: new Date(),
    }] }));
  }, [updateSessionState]);

  // Narration messages — root agent dispatch lines and per-tool
  // stream updates ("data arm calls read_file", "data arm · read_file
  // · 0.2s"). They live in the in-memory session state and persist for
  // the lifetime of the session (the 10s REST poll preserves them via
  // `loadSessionMessages` merge). On a fresh page reload they're gone
  // because narration events aren't persisted server-side — that's
  // fine: narration is a live trace of activity, not history.
  const pushTransientNarration = useCallback((sessionId: string, text: string, timestamp?: Date) => {
    if (!sessionId || !text.trim()) return;
    const id = `narr-${sessionId}-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
    updateSessionState(sessionId, (prev) => ({
      ...prev,
      messages: [
        ...prev.messages,
        {
          id,
          role: 'narration',
          content: text,
          timestamp: timestamp ?? new Date(),
        },
      ],
    }));
  }, [updateSessionState]);

  // Load sessions from backend
  const loadSessions = useCallback(async () => {
    if (workspaceLoadingRef.current) return [];
    const workspaceId = api.getWorkspaceId();
    try {
      const { sessions: items } = await queryClient.fetchQuery(launcherSessionsQuery(workspaceId));
      if (api.getWorkspaceId() !== workspaceId) return [];
      setSessionListError(null);
      setKnownSessionScope({ workspaceId, ids: new Set(items.map(session => session.id)) });
      setSessions(items);
      setPendingDraft(current => items.some(item => item.id === current && item.messageCount > 0) ? null : current);
      return items.filter(item => item.status === 'active');
    } catch (error) {
      // History shows the shared rate-limit pause; avoid a second overlay.
      if (!(error instanceof ApiError && error.status === 429)) {
        setSessionListError('Session list could not refresh. It will retry automatically.');
      }
    }
    return [];
  }, [queryClient, setPendingDraft]);

  // Load messages for a session
  // `mustLoad`: while a load is running or paused, run once more after it
  // instead of skipping.
  const loadSessionMessages = useCallback(async function loadHistory(sessionId: string, mustLoad = false) {
    if (mustLoad && !paneRoot.current?.isConnected) return;
    const workspaceId = api.getWorkspaceId();
    const scope = JSON.stringify([workspaceId, sessionId]);
    const destination = destinationRef.current;
    if (destination.workspaceId !== workspaceId || destination.activeSessionId !== sessionId) return;
    if (workspaceLoadingRef.current) return;
    if (historyInFlightRef.current.has(scope)) {
      if (mustLoad) monitorHistoryRefreshRef.current.add(scope);
      return;
    }
    const pauseFor = (historyPauseUntilRef.current.get(scope) ?? 0) - Date.now();
    if (pauseFor > 0) {
      if (mustLoad && !monitorHistoryTimersRef.current.has(scope)) {
        const timer = setTimeout(() => {
          monitorHistoryTimersRef.current.delete(scope);
          if (api.getWorkspaceId() === workspaceId) void loadHistory(sessionId, true);
        }, pauseFor);
        monitorHistoryTimersRef.current.set(scope, timer);
      }
      return;
    }
    historyInFlightRef.current.add(scope);
    const revision = (messageLoadsRef.current.get(sessionId) ?? 0) + 1;
    messageLoadsRef.current.set(sessionId, revision);
    try {
      const data = await api.get<HistoryPage>(historyPath(sessionId), { retryRateLimit: false }).catch((error: unknown) => {
        if (api.getWorkspaceId() === workspaceId && error instanceof ApiError && (error.status === 404 || error.status === 410)) clearPendingDraft(sessionId);
        throw error;
      });
      if (api.getWorkspaceId() !== workspaceId) return;
      if (Array.isArray(data?.messages)) setKnownHistoryScope(previous => {
        const ids = previous?.workspaceId === workspaceId ? previous.ids : undefined;
        return ids?.has(sessionId) ? previous : { workspaceId, ids: new Set([...(ids ?? []), sessionId]) };
      });
      if (data?.messages?.some(message => message.role === 'user' || message.role === 'assistant')) clearPendingDraft(sessionId);
      const msgs = data?.messages?.length
        ? data.messages.map(historyMessage)
        : [welcomeMessage()];

      updateSessionState(sessionId, prev => {
        if (revision < (appliedMessageLoadsRef.current.get(sessionId) ?? 0)) return prev;
        appliedMessageLoadsRef.current.set(sessionId, revision);
        const first = data?.hasMore ? data.messages[0] : undefined;
        const page = new Set(msgs.map(message => message.id));
        // More than a page arrived since the last load: what is shown would
        // leave a hole, so start again from this page.
        const hole = !!first && prev.older !== undefined && !prev.messages.some(message => page.has(message.id));
        const from = hole ? new Date(first.createdAt).getTime() : 0;
        return {
          ...prev,
          previousCompanion: data?.previousCompanion,
          protectionLevel: data?.protectionLevel,
          messages: reconcileChatMessages(msgs, hole ? prev.messages.filter(message => new Date(message.timestamp).getTime() >= from) : prev.messages),
          older: prev.older === undefined || hole ? (first ? { cursor: first.id, state: 'more' } : null) : prev.older,
        };
      });

      // Restore agent activity and file changes for this session
      const restoredAgents = new Map<string, TrackedAgent>();
      const restoredFileChanges: FileChange[] = [];
      let backfillPending = false;
      {
        const agentData = await api.get<{ agents: Array<{ id: string; sessionId: string; role: string; root?: boolean; model: string; status: string; completionReason?: AgentCompletionReason; createdAt: string; completedAt?: string; durationMs?: number; iteration: number }> }>(`/agents?sessionId=${encodeURIComponent(sessionId)}`);
        const sessionAgents = [...(agentData?.agents || [])].sort((a, b) => {
          const active = (status: string) => status === 'running' || status === 'idle' ? 0 : 1;
          return active(a.status) - active(b.status)
            || (agentHistoryCacheRef.current.get(a.id)?.fetchedAt ?? 0) - (agentHistoryCacheRef.current.get(b.id)?.fetchedAt ?? 0);
        });
        // Up to four agents' event pages per load, in the order above; they
        // don't depend on each other, so they're fetched side by side.
        let eventRequests = 0;
        const eventPages = await Promise.all(sessionAgents.map((a) => {
          const cachedHistory = agentHistoryCacheRef.current.get(a.id);
          const finished = a.status !== 'running' && a.status !== 'idle';
          if (eventRequests >= 4 || (finished && cachedHistory?.complete)) return null;
          eventRequests++;
          return fetchPersistedAgentEvents(a.id, cachedHistory?.cursor ?? 0, 1);
        }));
        if (api.getWorkspaceId() !== workspaceId) return;
        for (const [agentIndex, a] of sessionAgents.entries()) {
          const cachedHistory = agentHistoryCacheRef.current.get(a.id);
          const toolCalls: ToolCallInfo[] = cachedHistory?.toolCalls.map((toolCall) => ({ ...toolCall })) ?? [];
          const agentFileChanges: FileChange[] = cachedHistory?.fileChanges.map((change) => ({ ...change })) ?? [];
          {
            const finished = a.status !== 'running' && a.status !== 'idle';
            const fetched = eventPages[agentIndex];
            const fetchHistory = fetched !== null;
            const evData = fetched ?? { events: [], nextCursor: cachedHistory?.cursor ?? 0, hasMore: true };
            for (const rawEvent of evData.events) {
              const ev = { ...rawEvent, data: rawEvent.data as any };
              if (ev.type === 'action') {
                // Standard agent tool calls (array format). Carries the rich
                // work-stream fields (title/input) so a cold reload shows the
                // same "Read poem.md" rows the live stream did (Thread 1).
                if (ev.data?.toolCalls) {
                  ev.data.toolCalls.forEach((tc: any, index: number) => {
                    upsertToolCall(toolCalls, {
                      id: String(tc.id || `event-${ev.seq}-tool-${index}`),
                      name: String(tc.name || ''),
                      argsSummary: tc.argsSummary,
                      title: tc.title,
                      input: tc.input,
                    });
                  });
                  // File changes come from explicit `file_change` events
                  // emitted by tool-executor.ts after a successful write — see
                  // the branch below. Don't try to parse paths out of
                  // `argsSummary` here: the summary is truncated to 120 chars
                  // and uses ", " as the field separator, so paths containing
                  // spaces (e.g. "C:/Users/patri/Github Reps/...") get cut off
                  // at the first space and we end up with a fake duplicate
                  // entry like "C:/Users/patri/Github" alongside the real one.
                }
                // Per-tool completion (tool_call_complete) — merge the streamed
                // status/duration/title/result onto the matching call so the
                // rich preview survives a page reload, not just the live stream.
                else if (ev.data?.type === 'tool_call_complete' && ev.data?.toolCallId) {
                  const d = ev.data;
                  const toolCallId = String(d.toolCallId);
                  const patch = {
                    status: typeof d.status === 'string' ? d.status : undefined,
                    durationMs: typeof d.durationMs === 'number' ? d.durationMs : undefined,
                    resultPreview: typeof d.resultPreview === 'string' ? d.resultPreview : undefined,
                    error: typeof d.error === 'string' ? d.error : undefined,
                    title: typeof d.title === 'string' ? d.title : undefined,
                    input: d.input as ToolInputPreview | undefined,
                    result: d.result as ToolResultPreview | undefined,
                  };
                  const idx = toolCalls.findIndex((tc) => tc.id === toolCallId);
                  if (idx >= 0) toolCalls[idx] = mergeToolCallRecord(toolCalls[idx], { ...toolCalls[idx], ...patch });
                  else upsertToolCall(toolCalls, { id: toolCallId, name: typeof d.name === 'string' ? d.name : '', ...patch });
                }
                // CLI agent tool use — restore with the adapter's real event id
                // so the paired cli_tool_result below flips the same row.
                else if (ev.data?.type === 'cli_tool_use' && ev.data?.toolName) {
                  upsertToolCall(toolCalls, {
                    id: ev.data.id ? String(ev.data.id) : `cli-restore-${a.id}-${toolCalls.length}`,
                    name: String(ev.data.toolName),
                    title: typeof ev.data.title === 'string' ? ev.data.title : undefined,
                    argsSummary: ev.data.args ? JSON.stringify(ev.data.args).slice(0, 80) : undefined,
                  });
                }
                // CLI agent tool result — restore the paired row's status by id.
                else if (ev.data?.type === 'cli_tool_result') {
                  const rid = ev.data.id ? String(ev.data.id) : undefined;
                  const isError = Boolean(ev.data.isError || ev.data.error);
                  const idx = rid ? toolCalls.findIndex((tc) => tc.id === rid) : -1;
                  if (idx >= 0) {
                    toolCalls[idx] = {
                      ...toolCalls[idx],
                      status: isError ? 'error' : 'completed',
                      resultPreview: typeof ev.data.output === 'string' ? ev.data.output.slice(0, 200) : undefined,
                    };
                  }
                }
                // File change events — restore for persistence across page loads
                else if (ev.data?.type === 'file_change' && ev.data?.path) {
                  agentFileChanges.push({
                    path: String(ev.data.path),
                    action: String(ev.data.action || 'write'),
                    agentId: a.id,
                    agentRole: a.role,
                    timestamp: a.createdAt,
                    content: ev.data.content as string | undefined,
                    oldContent: ev.data.oldContent as string | undefined,
                  });
                }
              }
            }
            if (fetchHistory) agentHistoryCacheRef.current.set(a.id, {
              fetchedAt: Date.now(),
              complete: finished && !evData.hasMore && !!cachedHistory,
              cursor: evData.nextCursor,
              toolCalls,
              fileChanges: agentFileChanges,
            });
            // More durable history to page in on a later load: an agent past
            // this load's four, a page that said there is more, or a finished
            // agent not yet confirmed complete. (A running agent's new events
            // arrive live.)
            const complete = agentHistoryCacheRef.current.get(a.id)?.complete === true;
            if (fetchHistory ? evData.hasMore || (finished && !complete) : !(finished && complete)) backfillPending = true;
          }
          restoredFileChanges.push(...agentFileChanges);
          const startTime = new Date(a.createdAt).getTime();
          const isFinished = a.status !== 'running' && a.status !== 'idle';
          const endTime = isFinished
            ? (a.completedAt ? new Date(a.completedAt).getTime() : (a.durationMs != null ? startTime + a.durationMs : startTime))
            : undefined;
          restoredAgents.set(a.id, {
            id: a.id,
            role: a.role,
            // Server-marked (from the depth-0 swarm node) — the root is Octipus
            // itself and the panel lists only what it dispatched.
            root: a.root === true,
            model: a.model,
            status: (isFinished ? (a.status === 'failed' ? 'failed' : a.status === 'stopped' || a.status === 'paused' ? 'stopped' : 'completed') : 'running') as TrackedAgent['status'],
            completionReason: a.completionReason,
            // A finished agent won't emit more results — clear any tool row that
            // was persisted without a result so it doesn't restore as a spinner.
            toolCalls: isFinished ? finalizePendingToolCalls(toolCalls) : toolCalls,
            startTime,
            endTime,
            durationMs: a.durationMs ?? (endTime != null ? endTime - startTime : undefined),
            // Server iteration count (turns) is authoritative — no client re-count.
            iterations: a.iteration || undefined,
          });
        }
      }

      if (api.getWorkspaceId() !== workspaceId) return;
      updateSessionState(sessionId, (prev) => {
        if (revision < (appliedMessageLoadsRef.current.get(sessionId) ?? 0)) return prev;
        // Merge by tool-call id. Durable history supplies the complete list;
        // live records overwrite matching fields with the newest status while
        // calls older than AgentManager's 200-event ring remain present.
        let mergedAgents = prev.trackedAgents;
        if (restoredAgents.size > 0) {
          mergedAgents = new Map(restoredAgents);
          Array.from(prev.trackedAgents.entries()).forEach(([id, liveAgent]) => {
            const restored = mergedAgents.get(id);
            if (!restored) {
              mergedAgents.set(id, liveAgent);
              return;
            }
            mergedAgents.set(id, {
              ...restored,
              toolCalls: mergeHistoricalAndLiveToolCalls(restored.toolCalls, liveAgent.toolCalls),
              // Anchor to the startTime the user already saw. The live value is
              // client-receipt time; `restored.startTime` is the DB createdAt
              // (different clock). Without this the card jumps position on the
              // first poll as its sortKey flips from one clock to the other.
              startTime: liveAgent.startTime ?? restored.startTime,
              // Live durationMs/endTime can be fresher than the DB row. Keep
              // endTime consistent with the anchored startTime + duration so
              // the elapsed display doesn't desync after the swap above.
              durationMs:
                liveAgent.durationMs && (!restored.durationMs || restored.durationMs === 0)
                  ? liveAgent.durationMs
                  : restored.durationMs,
              endTime: liveAgent.endTime ?? restored.endTime,
            });
          });
        }
        // Merge restored file changes with any live-tracked ones
        const mergedFileChanges = restoredFileChanges.length > 0
          ? [...restoredFileChanges, ...prev.fileChanges.filter(fc =>
              !restoredFileChanges.some(r => r.path === fc.path && r.agentId === fc.agentId)
            )]
          : prev.fileChanges;
        return { ...prev, messages: prev.messages, trackedAgents: mergedAgents, fileChanges: mergedFileChanges };
      });
      setHistoryBackfill((prev) => {
        if (prev.has(sessionId) === backfillPending) return prev;
        const next = new Set(prev);
        if (backfillPending) next.add(sessionId);
        else next.delete(sessionId);
        return next;
      });
      setHistoryErrors(prev => ({ ...prev, [sessionId]: '' }));
    } catch (error) {
      if (api.getWorkspaceId() !== workspaceId || (error instanceof ApiError && error.body.code === 'read_scope_changed')) return;
      if (error instanceof ApiError && error.status === 429) {
        historyPauseUntilRef.current.set(scope, Date.now() + error.retryAfterMs);
        if (mustLoad) monitorHistoryRefreshRef.current.add(scope);
        setHistoryErrors(prev => ({ ...prev, [sessionId]: 'Chat sync is taking a short pause because the server limited automatic refreshes. Your agent continues working. Sync resumes automatically.' }));
      } else {
        setHistoryErrors(prev => ({ ...prev, [sessionId]: 'Chat sync is temporarily unavailable. Your displayed messages are kept; Octipus will retry automatically.' }));
      }
    } finally {
      historyInFlightRef.current.delete(scope);
      // A completion can arrive while a history snapshot predating it is loading.
      if (monitorHistoryRefreshRef.current.delete(scope) && api.getWorkspaceId() === workspaceId) {
        void loadHistory(sessionId, true);
      }
    }
  }, [updateSessionState, clearPendingDraft]);

  /** Put the page before the oldest loaded message above it. */
  const older = activeState?.older;
  const loadOlderMessages = useCallback(async () => {
    if (!activeSessionId || !older || older.state === 'loading') return;
    const workspaceId = api.getWorkspaceId();
    const { cursor } = older;
    // Only while the transcript still starts where this page ends.
    const apply = (change: (prev: SessionState) => Partial<SessionState>) => {
      if (api.getWorkspaceId() !== workspaceId) return;
      updateSessionState(activeSessionId, prev => prev.older?.cursor === cursor ? { ...prev, ...change(prev) } : prev);
    };
    apply(() => ({ older: { cursor, state: 'loading' } }));
    try {
      const page = await api.get<HistoryPage>(historyPath(activeSessionId, cursor), { retryRateLimit: false });
      apply(prev => {
        const shown = new Set(prev.messages.map(message => message.id));
        return {
          messages: [...page.messages.filter(row => !shown.has(row.id)).map(historyMessage), ...prev.messages],
          older: page.hasMore && page.messages.length ? { cursor: page.messages[0].id, state: 'more' } : null,
        };
      });
    } catch (error) {
      console.error('Loading older messages failed', error);
      apply(() => ({ older: { cursor, state: 'failed' } }));
    }
  }, [activeSessionId, older, updateSessionState]);

  useEffect(() => {
    const timers = monitorHistoryTimersRef.current;
    const pending = monitorHistoryRefreshRef.current;
    return () => {
      for (const timer of timers.values()) clearTimeout(timer);
      timers.clear();
      pending.clear();
    };
  }, [workspaceId, activeSessionId]);

  useEffect(() => {
    setMounted(true);
  }, []);

  // Resolve the recent list in the selected workspace. A direct link can open
  // a conversation outside that list, but a workspace switch must leave a
  // conversation that is absent from the newly selected space.
  useEffect(() => {
    if (!mounted || workspaceLoading) return;
    if (selectionWorkspaceId === undefined) setSelectionWorkspaceId(workspaceId);
    if (switchingWorkspace) {
      setSessionStates(new Map());
      setHistoryBackfill(new Set());
      setHistoryErrors({});
      setActivityBySession({});
      setToolSelection(null);
      setIsLoading(false);
      setStatusMessage(null);
      setStreaming(null);
      setRealtimeMode(false);
      agentHistoryCacheRef.current.clear();
      appliedMessageLoadsRef.current.clear();
      inlineUiReportsRef.current.clear();
      liveInlineUiRef.current.clear();
      ownSessionsRef.current.clear();
      pendingSendRef.current = null;
      unansweredSendRef.current = null;
      pendingActionRef.current = null;
      pendingResendRef.current?.done('The workspace changed before your message was sent.');
      pendingResendRef.current = null;
    } else if (activeSessionId && !isSidePane) {
      localStorage.setItem(STORAGE_KEY_ACTIVE, activeSessionId);
    }
    const version = selectionVersion.current;
    void loadSessions().then(items => {
      if (api.getWorkspaceId() !== workspaceId || selectionVersion.current !== version || newSessionParam === '1') return;
      if (switchingWorkspace) {
        const target = items.find(session => session.id === selectedSessionId)?.id ?? items[0]?.id;
        if (target) activateSession(target, true);
        else {
          selectionVersion.current++;
          setActiveSessionId(null);
          setSelectionWorkspaceId(workspaceId);
          writeSession(null);
        }
        return;
      }
      // A list that comes late must not open an old chat under a new one:
      // the next message would go there.
      if (!activeSessionId && !sessionParam && !choosingNewSession.current && !creatingSession.current) {
        const saved = !isSidePane ? localStorage.getItem(STORAGE_KEY_ACTIVE) : null;
        const target = items.find(session => session.id === saved)?.id ?? items[0]?.id;
        if (target) activateSession(target, true);
      }
    });
  // Navigate only when resolving the workspace, never on a background list refresh.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [workspaceId, mounted, workspaceLoading]);

  useEffect(() => {
    if (activeSessionId && !workspaceLoading) void loadSessionMessages(activeSessionId);
  }, [activeSessionId, activeWorkspace?.id, workspaceLoading, loadSessionMessages]);

  // Poll the open session's history only when the gateway can't deliver it:
  // the connection is down, or the session belongs to an external channel
  // (Telegram, Slack…) whose turns run outside any gateway connection. A
  // live web session gets its messages as events, and a reconnect reloads;
  // it polls only until its agents' earlier history is paged in.
  const activeRecord = list.data?.sessions.find(session => session.id === activeSessionId) ?? sessions.find(session => session.id === activeSessionId);
  const activeChannelType = activeRecord?.channelType;
  const pollHistory = gatewayStatus !== 'connected' || EXTERNAL_CHANNELS.has(activeChannelType ?? '')
    || (!!activeSessionId && historyBackfill.has(activeSessionId));
  useEffect(() => {
    if (!activeSessionId || !pollHistory) return;
    const interval = setInterval(() => {
      if (document.visibilityState === 'hidden') return;
      void loadSessionMessages(activeSessionId);
    }, 10_000); // Every 10 seconds
    return () => clearInterval(interval);
  }, [activeSessionId, pollHistory, loadSessionMessages]);

  // The list still changes without this tab (a channel opens a session, a
  // title is set): refresh it on its own, less often, while history is live.
  useEffect(() => {
    if (isSidePane) return;
    const interval = setInterval(() => {
      if (document.visibilityState === 'hidden') return;
      void loadSessions();
    }, 60_000);
    return () => clearInterval(interval);
  }, [isSidePane, loadSessions]);

  // On every (re)connect: the session list and the open session may have
  // moved while this tab was offline.
  useEffect(() => gateway.onStatus((status) => {
    if (status !== 'connected') return;
    void loadSessions();
    if (activeSessionIdRef.current) void loadSessionMessages(activeSessionIdRef.current);
  }), [gateway, loadSessions, loadSessionMessages]);

  // The open session's missed events are replayed after a reconnect.
  useEffect(() => (activeSessionId ? gateway.watchSession(activeSessionId) : undefined), [gateway, activeSessionId]);
  // Its kept messages (S7), read again on every (re)connect.
  useEffect(() => {
    if (activeSessionId && gatewayStatus === 'connected' && !remoteWorkspace) gateway.send({ type: 'chat.queue.list', sessionId: activeSessionId });
  }, [gateway, gatewayStatus, activeSessionId, remoteWorkspace]);

  useGatewayMessages((message: GatewayMessage) => {
    if (message.type === 'event') {
      handleGatewayEvent(message.event);
    } else if (message.type === 'replay' && message.gap) {
      // More was missed than the server kept (or this tab saw nothing of the
      // session live): reload the transcript, again when a load under way
      // may have read it before.
      if (message.sessionId === activeSessionId) void loadSessionMessages(message.sessionId, true);
    } else if (message.type === 'browser.element') {
      setPickedElement(message);
    } else if (message.type === 'chat.aside') {
      // A closed card, or an earlier question's late answer, stays away.
      setSideAnswers(previous => previous[message.sessionId]?.question === message.question
        ? { ...previous, [message.sessionId]: { question: message.question, answer: message.answer } }
        : previous);
    } else if (message.type === 'chat.delivery' && message.unparked) {
      // The turn it was parked for refused it: Stop & send is offered.
      const why = message.reason;
      const id = message.followupId;
      if (why && id) setCannotSteer(prev => ({ ...prev, [message.sessionId]: { ...prev[message.sessionId], [id]: why } }));
    } else if (message.type === 'chat.delivery') {
      // A refused resend leaves what runs alone.
      const untouched = message.outcome === 'refused' && settleResend(message.turnId, message.reason ?? 'The server refused it.') && stillBusy();
      if (message.sessionId === activeSessionId) {
        if (!untouched) changeActivity(message.sessionId, previous => deliveryActivity(previous, message));
        if (!message.control && message.outcome !== 'refused' && !(message.outcome === 'steered' && message.reason)) {
          // A turn runs now, or one took the message: a command sent since goes next to it.
          if (message.turnId === unansweredSendRef.current) unansweredSendRef.current = null;
          else if (unansweredSendRef.current) loadingBeforeSendRef.current = true;
        }
      }
      if (message.outcome === 'steered' && message.reason) {
        const text = message.reason;
        if (message.sessionId === activeSessionId) setIsLoading(false);
        updateSessionState(message.sessionId, prev => ({ ...prev, messages: [...prev.messages.map(m =>
          m.role === 'user' && message.turnId && m.turnId === message.turnId ? { ...m, steer: 'unconfirmed' as const, steerTurn: message.turnId } : m),
        { id: `unconfirmed-${message.turnId ?? Date.now()}`, role: 'system', content: text, timestamp: new Date() }] }));
      } else if (message.outcome === 'steered' && message.turnId && ownTurnsRef.current.has(message.turnId)) {
        // Joined the running turn: waiting to be read until the root says so.
        const turnId = message.turnId;
        updateSessionState(message.sessionId, prev => ({ ...prev, messages: prev.messages.map(m =>
          m.role === 'user' && m.turnId === turnId ? { ...m, steer: 'waiting' as const, steerTurn: turnId, steerSince: Date.now() } : m) }));
        setSteerState(message.sessionId, receiptsOf(message.sessionId).steered(turnId), 'read');
        if (receiptsOf(message.sessionId).isHanded(turnId)) markSteers(message.sessionId, [turnId], { steerHanded: true });
      }
      if (message.outcome === 'queued' && message.followupId) {
        if (message.turnId) keptTurnsRef.current.add(message.turnId);
        // Asked to steer, but the running turn takes none: Stop & send is offered.
        const why = message.reason;
        // Parked for this tab's starting turn: it joins it, no Stop & send to offer.
        if (why && message.mode !== 'queue' && !message.parked) {
          const id = message.followupId;
          setCannotSteer(prev => ({ ...prev, [message.sessionId]: { ...prev[message.sessionId], [id]: why } }));
        }
      }
      clearPendingDraft(message.sessionId);
      // The server took this tab's send (steered, queued, started): a later
      // error frame is not its refusal. Other events of the session are not
      // this answer — a running turn's stream can arrive before the refusal.
      const pending = pendingSendRef.current;
      if (message.sessionId === pending?.sid && message.turnId === pending.turnId) pendingSendRef.current = null;
      if (message.sessionId === pendingActionRef.current?.sid) pendingActionRef.current = null;
    } else if (message.type === 'chat.queue.result') {
      handleQueueResult(message);
    } else if (message.type === 'error') {
      handleSendRefused(message);
    }
  });

  /** The server's list of kept messages. An unsaved edit of one that waits no more is given back. */
  const showQueue = (sessionId: string, items: QueuedChatMessage[]) => {
    for (const item of items) if (item.turnId) keptTurnsRef.current.add(item.turnId);
    setQueues(prev => ({ ...prev, [sessionId]: items }));
    for (const [id, edit] of queueDraftsRef.current) {
      if (edit.sessionId !== sessionId || items.some(item => item.id === id && item.status !== 'dispatching')) continue;
      queueDraftsRef.current.delete(id);
      const why = 'That message no longer waits, so the edit was not applied.';
      if (sessionId === activeSessionId) {
        composerRef.current?.appendText(edit.draft);
        noteInChat(sessionId, `${why} The edited text is back in the composer.`);
      } else noteInChat(sessionId, `${why} The edited text was:\n\n> ${edit.draft.replace(/\n/g, '\n> ')}`);
    }
  };
  /** The answer to this tab's `chat.queue.*` frame (S7). */
  const handleQueueResult = (message: Extract<GatewayMessage, { type: 'chat.queue.result' }>) => {
    const sessionId = message.sessionId;
    if (message.op === 'chat.queue.list' && message.items) {
      showQueue(sessionId, message.items);
      return;
    }
    if (message.op === 'chat.steer.restart') {
      // Done: the turn stops and the steer comes back as the queue's first.
      const turnId = message.turnId;
      if (message.result !== 'done' && turnId && restartingRef.current.delete(turnId)) {
        // Refused: not offered again for this steer.
        markSteers(sessionId, [turnId], { steerStopping: false, steerHanded: true });
        noteInChat(sessionId, `Nothing was stopped: ${message.reason ?? 'the steer is not waiting any more.'}`);
      }
      return;
    }
    const id = message.id;
    if (message.op === 'chat.queue.promote' && message.result === 'refused' && id) {
      const why = message.reason ?? 'The running turn takes no steer.';
      setCannotSteer(prev => ({ ...prev, [sessionId]: { ...prev[sessionId], [id]: why } }));
      return;
    }
    if (message.op === 'chat.queue.promote' && message.result === 'done' && id && promotedRef.current.has(id)) {
      const turnId = promotedRef.current.get(id)!;
      promotedRef.current.delete(id);
      joinRunningTurn(sessionId, turnId);
      return;
    }
    if (id) promotedRef.current.delete(id);
    const saved = id ? savedEditsRef.current.get(id) : undefined;
    if (id) savedEditsRef.current.delete(id);
    if (message.result === 'dispatched' && saved !== undefined) {
      // The edit came too late: the message went out as it was. The edited text is not lost.
      composerRef.current?.appendText(saved);
      noteInChat(sessionId, 'That message had already started, so the edit was not applied. The edited text is back in the composer.');
    } else if (message.result === 'dispatched') noteInChat(sessionId, 'That message had already started; nothing was changed.');
  };

  /** A kept message of this tab was steered (promoted): it joins the running turn, at the end of the transcript. */
  const joinRunningTurn = (sessionId: string, turnId: string) => {
    if (!keptTurnsRef.current.delete(turnId)) return;
    updateSessionState(sessionId, prev => {
      const moved = prev.messages.find(m => m.role === 'user' && m.turnId === turnId);
      if (!moved) return prev;
      return { ...prev, messages: [...prev.messages.filter(m => m !== moved), { ...moved, steer: 'waiting', steerTurn: turnId, steerSince: Date.now() }] };
    });
    setSteerState(sessionId, receiptsOf(sessionId).steered(turnId), 'read');
    if (receiptsOf(sessionId).isHanded(turnId)) markSteers(sessionId, [turnId], { steerHanded: true });
  };

  /** Send a `chat.queue.*` frame for the open session. */
  const queueOp = (frame: Record<string, unknown>) => {
    const sessionId = activeSessionId;
    if (!sessionId) return;
    if (!gateway.send({ ...frame, sessionId } as ClientMessage)) noteInChat(sessionId, 'Not connected. The queue was not changed.');
  };
  const queueActions = {
    onHold: (id: string) => queueOp({ type: 'chat.queue.edit', id, action: 'hold' }),
    onSave: (id: string, content: string) => {
      savedEditsRef.current.set(id, content);
      queueOp({ type: 'chat.queue.edit', id, action: 'save', content });
      const turnId = queues[activeSessionId ?? '']?.find(item => item.id === id)?.turnId;
      if (turnId && activeSessionId) updateSessionState(activeSessionId, prev => ({ ...prev, messages: prev.messages.map(m => m.turnId === turnId ? { ...m, content } : m) }));
    },
    onRelease: (id: string) => queueOp({ type: 'chat.queue.edit', id, action: 'release' }),
    onDelete: (id: string) => {
      const turnId = queues[activeSessionId ?? '']?.find(item => item.id === id)?.turnId;
      if (turnId) deletedQueuedRef.current.add(turnId);
      queueOp({ type: 'chat.queue.cancel', id });
    },
    onSteer: (id: string) => {
      const turnId = queues[activeSessionId ?? '']?.find(item => item.id === id)?.turnId;
      if (turnId) promotedRef.current.set(id, turnId);
      queueOp({ type: 'chat.queue.promote', id });
    },
    onStopAndSend: (id: string) => queueOp({ type: 'chat.queue.promote', id, restart: true }),
    onReorder: (ids: string[]) => {
      // Shown in the new order at once; the server's list follows.
      if (activeSessionId) setQueues(prev => {
        const items = prev[activeSessionId] ?? [];
        const ordered = ids.map(id => items.find(item => item.id === id)).filter((item): item is QueuedChatMessage => !!item);
        return { ...prev, [activeSessionId]: [...ordered, ...items.filter(item => !ids.includes(item.id))] };
      });
      queueOp({ type: 'chat.queue.reorder', ids });
    },
    onDraft: (id: string, draft: string | null) => {
      if (draft === null || !activeSessionId) queueDraftsRef.current.delete(id);
      else queueDraftsRef.current.set(id, { sessionId: activeSessionId, draft });
    },
  };
  /** Mod+Shift+Enter: the first queued message that can be a steer. */
  const steerFirstQueued = () => {
    const first = (queues[activeSessionId ?? ''] ?? []).find(item => item.status === 'pending' && !item.hasFiles && !item.content.trimStart().startsWith('/'));
    if (first) queueActions.onSteer(first.id);
  };

  /**
   * Stop the running turn. The server drops this tab's queued messages with
   * it; what the agent had not read yet comes back to the composer
   * (`session.stopped`), so nothing typed is lost.
   */
  const stopTurn = () => {
    const sessionId = activeSessionId;
    if (!sessionId) return;
    stoppingRef.current = sessionId;
    if (!gateway.send({ type: 'session.stop', sessionId })) {
      stoppingRef.current = null;
      noteInChat(sessionId, 'Not connected. Nothing was stopped.');
    }
  };
  /**
   * The running turn ended and a Stop & send's steer did not come back (`returned` goes first): say so, offer it no more.
   * Not on a command's answer, nor on the end of a queued message (`turnId`): those end no running turn.
   */
  const settleRestarts = (sessionId: string, payload: Record<string, unknown>) => {
    if (payload.control === true) return;
    const ended = typeof payload.turnId === 'string' ? payload.turnId : undefined;
    if (ended && (keptTurnsRef.current.has(ended) || queues[sessionId]?.some(item => item.turnId === ended))) return;
    const stuck = (sessionStates.get(sessionId)?.messages ?? [])
      .filter(m => m.role === 'user' && m.steerTurn && restartingRef.current.has(m.steerTurn))
      .map(m => m.steerTurn!);
    if (!stuck.length) return;
    for (const turnId of stuck) restartingRef.current.delete(turnId);
    markSteers(sessionId, stuck, { steerStopping: false, steerHanded: true });
    noteInChat(sessionId, 'The turn stopped, but your message did not go back to the queue.');
  };
  /** After a stop: the unread steers and dropped queued messages, back in the composer. */
  const restoreUnread = (sessionId: string) => {
    const unread = receiptsOf(sessionId).drain();
    const state = sessionStates.get(sessionId);
    const steers = (state?.messages ?? []).filter(m => m.role === 'user' && m.steer === 'waiting' && m.steerTurn && unread.includes(m.steerTurn));
    const queued = (queues[sessionId] ?? []).filter(item => item.status === 'pending');
    const texts = [...steers.map(m => m.content), ...queued.map(item => queueDraftsRef.current.get(item.id)?.draft ?? item.content)];
    for (const item of queued) queueDraftsRef.current.delete(item.id);
    if (steers.length) setSteerState(sessionId, steers.map(m => m.steerTurn!), undefined);
    if (!texts.length) return;
    for (const item of queued) if (item.turnId) deletedQueuedRef.current.add(item.turnId);
    composerRef.current?.appendText(texts.join('\n\n'));
    const quoted = texts.map(text => `> ${text.replace(/\n/g, '\n> ')}`).join('\n\n');
    noteInChat(sessionId, `Stopped before the agent read ${texts.length === 1 ? 'this message' : 'these messages'}; ${texts.length === 1 ? 'it is' : 'they are'} back in the composer:\n\n${quoted}`);
  };

  // A notification is delivered in-app while any conversation is open in
  // this tab. The last closing pane releases the shared inbox registration.
  useEffect(() => {
    if (gatewayStatus !== 'connected') return;
    const count = chatInboxUsers.get(gateway) ?? 0;
    chatInboxUsers.set(gateway, count + 1);
    if (!count) gateway.send({ type: 'subscribe', resources: [CHAT_INBOX_RESOURCE] });
    return () => {
      const remaining = (chatInboxUsers.get(gateway) ?? 1) - 1;
      if (remaining > 0) chatInboxUsers.set(gateway, remaining);
      else {
        chatInboxUsers.delete(gateway);
        gateway.send({ type: 'unsubscribe', resources: [CHAT_INBOX_RESOURCE] });
      }
    };
  }, [gateway, gatewayStatus]);

  /**
   * Does an event of `sessionId` drive this tab's spinner, status line and
   * streamed text? Only the open session's do: every tab gets every turn
   * event of its user, and another tab's turn must not touch this one.
   */
  const concernsThisTab = (sessionId: string | null | undefined): boolean => !sessionId || sessionId === activeSessionId;

  /** Open a session an event names, when none is open and this tab created it. */
  const adoptOwnSession = (sessionId: string) => {
    if (!activeSessionId && ownSessionsRef.current.has(sessionId)) setActiveSessionId(sessionId);
  };

  /**
   * An `error` frame while this tab's send is pending: the server refused the
   * `chat.send` before any turn started (too long, rate-limited, the session
   * is gone), so no `chat.error` follows. Stop waiting and say why. A
   * `CHAT_ERROR` is a turn that failed: its `chat.error` event reports it.
   */
  const handleSendRefused = (message: Extract<GatewayMessage, { type: 'error' }>) => {
    const pending = pendingSendRef.current;
    // A resend waits on its own: a command may be sent after it. One dropped
    // from the queue is told by the `chat.error` that follows.
    const resend = message.code === 'CHAT_CANCELLED' ? null : pendingResendRef.current;
    // A send's correlation ID distinguishes it from refusals for other turns.
    const refused = [pending, resend].find(send => send && message.sessionId === send.sid && message.turnId === send.turnId);
    if (!refused) return;
    const { sid, turnId } = refused;
    const text = message.message;
    if (pending?.turnId === turnId) pendingSendRef.current = null;
    if (settleResend(turnId, text)) {
      if (!stillBusy()) changeActivity(sid, () => ({ status: 'failed', detail: text }));
      return;
    }
    unansweredSendRef.current = null;
    changeActivity(sid, () => ({ status: message.code === 'CHAT_CANCELLED' ? 'stopped' : 'failed', detail: text }));
    if (pendingActionRef.current?.sid === sid) {
      pendingActionRef.current.refused(text);
      pendingActionRef.current = null;
    }
    if (sid === activeSessionId) {
      setIsLoading(loadingBeforeSendRef.current);
      if (!loadingBeforeSendRef.current) setStatusMessage(null);
    }
    updateSessionState(sid, (prev) => ({
      ...prev,
      messages: [...prev.messages, {
        id: `refused-${Date.now()}`,
        role: 'system',
        content: `Message not sent: ${text}`,
        timestamp: new Date(),
      }],
    }));
  };

  /** The turn that ran is over: nothing for a command sent meanwhile to go back to. */
  const turnOver = () => {
    loadingBeforeSendRef.current = false;
    busyBeforeSendRef.current = false;
    setIsLoading(false);
    setStatusMessage(null);
  };

  /** The latest send over REST in `sid` that still has no answer, `except` aside. */
  const unansweredRestSend = (sid: string, except: string | null) =>
    [...restSendsRef.current].findLast(([turnId, session]) => session === sid && turnId !== except)?.[0] ?? null;

  /** Does something else than the send that just ended still run? */
  const stillBusy = () => loadingBeforeSendRef.current || busyBeforeSendRef.current || unansweredSendRef.current !== null;

  /** This tab's command is answered: back to what the session did before it. */
  const commandAnswered = (sid: string, result: Parameters<typeof responseActivity>[0]) => {
    const command = unansweredSendRef.current;
    // Sent over REST before it, and still running: that one's answer ends the work.
    unansweredSendRef.current = unansweredRestSend(sid, command);
    if (sid !== activeSessionIdRef.current || loadingBeforeSendRef.current || unansweredSendRef.current) return;
    setIsLoading(false);
    setStatusMessage(null);
    if (!busyBeforeSendRef.current) changeActivity(sid, () => responseActivity(result));
  };

  /** This tab's resend `turnId` was not done: its editor says why and keeps the text. */
  const settleResend = (turnId: unknown, refused: string): boolean => {
    const resend = pendingResendRef.current;
    if (!resend || resend.turnId !== turnId) return false;
    pendingResendRef.current = null;
    if (!unansweredSendRef.current || unansweredSendRef.current === resend.turnId) unansweredSendRef.current = unansweredRestSend(resend.sid, resend.turnId);
    if (resend.sid === activeSessionId) {
      const running = loadingBeforeSendRef.current || unansweredSendRef.current !== null;
      setIsLoading(running);
      if (!running) setStatusMessage(null);
    }
    resend.done(refused);
    return true;
  };

  // The server may or may not have the frame: if it does, `chat.rewound` is
  // replayed on reconnect and removes the message together with its editor.
  useEffect(() => {
    if (gatewayStatus === 'connected' || !pendingResendRef.current) return;
    const { sid, turnId } = pendingResendRef.current;
    if (pendingSendRef.current?.turnId === turnId) pendingSendRef.current = null;
    changeActivity(sid, () => ({ status: 'failed', detail: 'The connection was lost.' }));
    settleResend(turnId, 'The connection was lost while sending. If the chat does not change once you are connected again, send it again.');
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [gatewayStatus]);

  /**
   * An earlier message was replaced (`chat.rewound`), from any tab: it and
   * everything after it leave the transcript, and a turn runs for the new one.
   */
  const handleRewound = (sid: string, messageId: string, turnId: unknown) => {
    const resend = pendingResendRef.current?.turnId === turnId ? pendingResendRef.current : null;
    if (resend) pendingResendRef.current = null;
    // Turns run one after the other: those that got as far as storing their
    // message ran before this one. What was sent over REST and is no longer
    // provisional here was stored too. A turn that still waits is answered later.
    const waits = new Set(sessionStates.get(sid)?.messages.map(message => message.role === 'user' && message.turnId));
    for (const [turn, session] of [...storedTurnsRef.current, ...[...restSendsRef.current].filter(([turn]) => !waits.has(turn))]) {
      if (session !== sid || turn === turnId) continue;
      replacedTurnsRef.current.add(turn);
      storedTurnsRef.current.delete(turn);
      restSendsRef.current.delete(turn);
      if (unansweredSendRef.current === turn) unansweredSendRef.current = null;
    }
    // A history request already on its way would bring the old part back.
    const revision = (messageLoadsRef.current.get(sid) ?? 0) + 1;
    messageLoadsRef.current.set(sid, revision);
    appliedMessageLoadsRef.current.set(sid, revision);
    updateSessionState(sid, prev => {
      const at = prev.messages.findIndex(message => message.id === messageId);
      const kept = prev.messages.slice(0, Math.max(at, 0));
      return {
        ...prev,
        messages: resend ? [...kept, resend.message] : kept,
        // Nothing left to page back from (or the message was further back
        // than this tab has loaded): the next load starts anew.
        older: kept.length ? prev.older : undefined,
      };
    });
    changeActivity(sid, () => ({ status: 'working', ...(typeof turnId === 'string' ? { turnId } : {}) }));
    if (concernsThisTab(sid)) {
      if (unansweredSendRef.current === turnId) unansweredSendRef.current = null;
      else if (unansweredSendRef.current) loadingBeforeSendRef.current = true;
      setIsLoading(true);
      setStatusMessage(null);
    }
    setStreaming(prev => (prev && prev.sessionId !== sid ? prev : null));
    resend?.done();
    // The message was further back than this tab had loaded.
    if (sessionStates.get(sid)?.messages.every(message => message.id !== messageId)) void loadSessionMessages(sid, true);
  };

  /**
   * Put a turn's answer in its session, once: the gateway event, for a turn
   * this tab sent over REST the response, and the stored row a reload reads
   * bring the same one, in any order. `messageId` names the row. The answer to
   * a command (`control`) leaves the agents of the turn that runs alone.
   */
  const addReply = (sid: string, data: { response?: string; messageId?: string; control?: boolean; agentId?: string; classification?: { type?: string }; metadata?: Record<string, any>; content?: unknown; media?: unknown; apps?: unknown }, turnId: string | undefined, event?: { id: string; timestamp: number }) => {
    const meta: MessageMetadata | undefined = data.metadata ? {
      model: data.metadata.model,
      tokens: data.metadata.tokens,
      latencyMs: data.metadata.latencyMs,
      cached: data.metadata.cached,
      limit: data.metadata.limit,
    } : undefined;

    // `/clear` returns the literal "[clear]" sentinel for webchat clients.
    // Wipe the visible message list and tracked agents/teams instead of
    // appending "[clear]" as an assistant message. The root agent side
    // has already recorded clearedAt on the session so future replies
    // ignore pre-clear history.
    if (typeof data.response === 'string' && data.response.trim() === '[clear]') {
      messageLoadsRef.current.set(sid, (messageLoadsRef.current.get(sid) ?? 0) + 1);
      appliedMessageLoadsRef.current.set(sid, messageLoadsRef.current.get(sid)!);
      updateSessionState(sid, () => ({
        messages: [
          welcomeMessage(),
          {
            id: Date.now().toString(),
            role: 'system',
            content: 'Session context cleared. Send a new message to start fresh.',
            timestamp: new Date(),
          },
        ],
        trackedAgents: new Map(),
        fileChanges: [],
      }));
      return;
    }
    updateSessionState(sid, (prev) => {
      // Finalize any agents still marked as 'running'.
      // If the response indicates the task was stopped/aborted, mark as 'stopped'.
      const responseText = typeof data.content === 'string' ? data.content : '';
      const wasStopped = responseText.includes('stopped') || responseText.includes('aborted');
      const finalStatus = wasStopped ? 'stopped' : 'completed';
      const now = Date.now();
      const next = new Map(prev.trackedAgents);
      Array.from(next.entries()).forEach(([id, agent]) => {
        if (agent.status === 'running' && !data.control) {
          const elapsed = now - agent.startTime;
          next.set(id, {
            ...agent,
            status: finalStatus,
            endTime: agent.endTime ?? now,
            // Keep existing durationMs if already set by worker_completed
            durationMs: agent.durationMs || elapsed,
          });
        }
      });
      const content = data.response ?? '';
      const repliedAt = event?.timestamp ?? Date.now();
      const askedAt = latestUserMessageTime(prev.messages);
      // Already shown: the same event (a replay), the same turn, or its
      // persisted row from the reload a reconnect does. Without the row's id
      // (it could not be stored, or an older server) that is a stored reply to
      // the latest question, with this text, from about this time.
      const shown = prev.messages.some((m) => {
        if (event && m.id === `gw-${event.id}`) return true;
        if (turnId && m.role === 'assistant' && m.turnId === turnId) return true;
        if (data.messageId) return m.id === data.messageId || m.messageId === data.messageId;
        if (m.role !== 'assistant' || m.content !== content || /^(\d+|gw-.+)$/.test(m.id)) return false;
        const at = new Date(m.timestamp).getTime();
        return at >= askedAt && Math.abs(at - repliedAt) < 60_000;
      });
      return {
        ...prev,
        trackedAgents: next,
        messages: shown ? prev.messages : [...prev.messages, {
          id: event ? `gw-${event.id}` : (Date.now() + 1).toString(),
          role: 'assistant',
          content,
          // Never before the message that asked (server and client clocks differ).
          timestamp: new Date(Math.max(repliedAt, askedAt + 1)),
          agentId: data.agentId,
          classification: data.classification?.type,
          metadata: meta,
          ...withMedia(mediaFromResult(data.media)),
          apps: mcpAppsFrom(data.apps),
          arrivedLiveAt: now,
          ...(turnId ? { turnId } : {}),
          ...(data.messageId ? { messageId: data.messageId } : {}),
        }],
      };
    });
  };

  /**
   * The reply of a finished turn (`chat.response`), from any tab of this
   * user. `event` is the gateway event: its id names the bubble, so a replay
   * of the same event, or the persisted copy REST brings back, is not shown
   * twice.
   */
  const handleChatResponse = (data: { response?: string; messageId?: string; control?: boolean; sessionId?: string; agentId?: string; classification?: { type?: string }; metadata?: Record<string, any>; content?: unknown; media?: unknown; apps?: unknown }, turnId?: string, event?: { id: string; timestamp: number }) => {
    // Interactive answers in a reply that arrives now may start at once (D10).
    if (typeof data.response === 'string') for (const id of inlineUiMarkerIds(data.response)) liveInlineUiRef.current.add(id);
    const streamSid = data.sessionId || activeSessionId;
    if (data.control) {
      if (streamSid && turnId && turnId === unansweredSendRef.current) commandAnswered(streamSid, data);
    } else {
      if (concernsThisTab(data.sessionId)) turnOver();
      setStreaming((prev) => (prev && prev.sessionId !== streamSid ? prev : null));
    }
    if (streamSid) {
      addReply(streamSid, data, turnId, event);

      const replySessionId = data.sessionId;
      if (replySessionId) {
        setSessions(prev => {
          if (prev.find(s => s.id === replySessionId)) return prev;
          return [{ id: replySessionId, title: 'New Chat', updatedAt: new Date().toISOString(), messageCount: 0, tokenCount: 0, status: 'active' }, ...prev];
        });
        adoptOwnSession(replySessionId);
      }
    }
  };

  /** A swarm lifecycle event (`swarm.*`). */
  const handleSwarmEvent = (data: { event: string; payload: unknown; timestamp?: number }, eventSessionId: string | undefined) => {
    // Persona narration: retain as a live activity update so the root agent
    // appears to "speak" while subagents work. Without this the bridge
    // emits but no surface displays it, which manifests as "narration
    // never fires" in the UI.
    if (data.event === 'swarm.narration') {
      const np = data.payload as { text?: string };
      const text = (np?.text ?? '').trim();
      const sid = eventSessionId || activeSessionId;
      if (text && sid) {
        adoptOwnSession(sid);
        pushTransientNarration(sid, text, new Date(data.timestamp ?? Date.now()));
      }
      return;
    }

    if (data.event === 'swarm.node_spawned' || data.event === 'swarm.node_completed') {
      if (eventSessionId) adoptOwnSession(eventSessionId);
      const p = data.payload as {
        nodeId: string;
        parentNodeId?: string | null;
        kind?: 'root' | 'agent' | 'subagent';
        role?: string;
        model?: string;
        status?: string;
        usedTokens?: number;
        durationMs?: number;
        error?: string;
      };
      // Use client-receipt time (Date.now()) — not the server-stamped
      // `data.timestamp` — for agent `startTime`. User messages are
      // stamped with the client clock, so mixing in a server clock
      // (even with small skew) lets agents sort *before* the message
      // that triggered them. Clamping to the latest user message
      // timestamp adds a belt-and-suspenders guarantee.
      const clientNow = Date.now();

      if (data.event === 'swarm.node_spawned' && eventSessionId && p.kind !== 'root') {
        updateSessionState(eventSessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const existing = next.get(p.nodeId);
          const minStart = latestUserMessageTime(prev.messages) + 1;
          next.set(p.nodeId, {
            id: p.nodeId,
            role: p.role || existing?.role || 'unknown',
            model: p.model || existing?.model || '',
            status: 'running',
            toolCalls: existing?.toolCalls ?? [],
            startTime: existing?.startTime ?? Math.max(clientNow, minStart),
            parentAgentId: p.parentNodeId ?? existing?.parentAgentId,
          });
          return { ...prev, trackedAgents: next };
        });
      }

      if (data.event === 'swarm.node_completed' && eventSessionId) {
        const tokens = typeof p.usedTokens === 'number' ? p.usedTokens : 0;
        const duration = typeof p.durationMs === 'number' ? p.durationMs : 0;
        updateSessionState(eventSessionId, (prev) => {
          const nextAgents = new Map(prev.trackedAgents);
          // Only finalize non-root agent nodes in the sidepanel agent
          // list. The root agent is not a tracked agent card.
          if (p.kind !== 'root') {
            const existing = nextAgents.get(p.nodeId);
            const resolvedStatus: TrackedAgent['status'] =
              p.status === 'completed' || p.status === 'cache_hit'
                ? 'completed'
                : p.status === 'cancelled' || p.status === 'stopped'
                  ? 'stopped'
                  : 'failed';
            const minStart = latestUserMessageTime(prev.messages) + 1;
            const fallbackStart = Math.max(clientNow - duration, minStart);
            const startTime = existing?.startTime ?? fallbackStart;
            nextAgents.set(p.nodeId, {
              id: p.nodeId,
              role: p.role || existing?.role || 'unknown',
              model: p.model || existing?.model || '',
              status: resolvedStatus,
              toolCalls: finalizePendingToolCalls(existing?.toolCalls ?? []),
              startTime,
              endTime: startTime + duration,
              durationMs: duration,
              totalTokens: tokens,
              error: p.error,
              iterations: existing?.iterations,
              parentAgentId: p.parentNodeId ?? existing?.parentAgentId,
            });
          }
          return { ...prev, trackedAgents: nextAgents };
        });
      }
    }
  };

  /**
   * One event of the user's, from the tab's gateway connection. Every tab of
   * the user gets the same events; each applies them to the session they
   * belong to.
   */
  const handleGatewayEvent = (event: GatewayEvent) => {
    if (switchingWorkspace || api.getWorkspaceId() !== workspaceId) return;
    const eventSessionId = event.sessionId;
    if (eventSessionId && eventSessionId !== activeSessionId && !(activeSessionId === null && ownSessionsRef.current.has(eventSessionId))) return;
    if (!eventSessionId && isSidePane) return;
    // The answer of a turn an edit replaced left the chat with it.
    if ((event.type === 'chat.response' || event.type === 'chat.error')
      && replacedTurnsRef.current.has((event.payload as { turnId?: string } | undefined)?.turnId ?? '')) return;
    if (eventSessionId) changeActivity(eventSessionId, previous => updateActivity(previous, event));
    const sid = eventSessionId || activeSessionId;
    const payload = (event.payload ?? {}) as Record<string, any>;

    switch (event.type) {
      case 'chat.response': {
        const result = (payload.response ?? {}) as Record<string, any>;
        // A guest's message the turn did not store waits again.
        if (sid) void queryClient.invalidateQueries({ queryKey: guestLinksKey(sid) });
        // The turn ended: what it took as steers was handled by it, or is
        // run next by the server; none waits to be read any more.
        if (sid && (!payload.turnId || !keptTurnsRef.current.has(payload.turnId))) {
          settleRestarts(sid, payload);
          setSteerState(sid, receiptsOf(sid).drain(), 'read');
        }
        // Answered without replacing anything (a spent budget): the reply says why.
        settleResend(payload.turnId, 'Your message was not sent. The reason is at the end of the chat.');
        handleChatResponse({ ...result, control: payload.control === true, sessionId: eventSessionId ?? result.sessionId }, typeof payload.turnId === 'string' ? payload.turnId : undefined, { id: event.id, timestamp: event.timestamp });
        refreshDistillNudge(eventSessionId ?? result.sessionId);
        void queryClient.invalidateQueries({ queryKey: selfChangesKey(sid) });
        if (payload.monitorWake === true && sid) void loadSessionMessages(sid, true);
        // The turn set the session's title and counts; the list isn't polled
        // as often while the gateway is live.
        void queryClient.invalidateQueries({ queryKey: launcherSessionsKey(api.getWorkspaceId()), refetchType: 'none' }).then(loadSessions);
        break;
      }

      // A finished turn's answer now carries the offer to distil it (published after the answer).
      case 'session.skill_nudge':
        refreshDistillNudge(eventSessionId);
        break;

      case 'chat.rewound':
        if (sid && typeof payload.messageId === 'string') handleRewound(sid, payload.messageId, payload.turnId);
        break;

      // A message is stored: this tab's own now goes by its row. One sent
      // elsewhere is fetched, and so is what is left above a resent one.
      case 'chat.sent': {
        if (!sid || typeof payload.messageId !== 'string') break;
        const stored = payload.messageId;
        // A kept message starts: it moves to the end, after the turn it waited for.
        if (typeof payload.turnId === 'string' && keptTurnsRef.current.delete(payload.turnId)) {
          const turnId = payload.turnId;
          updateSessionState(sid, prev => {
            const moved = prev.messages.find(m => m.role === 'user' && m.turnId === turnId);
            return moved ? { ...prev, messages: [...prev.messages.filter(m => m !== moved), moved] } : prev;
          });
        }
        if (typeof payload.turnId === 'string') {
          storedTurnsRef.current.set(payload.turnId, sid);
          // It waited while earlier messages were edited, and runs only now.
          replacedTurnsRef.current.delete(payload.turnId);
        }
        // Its answer carries the turn's id too.
        const sent = (message: ChatMessageData) => message.role === 'user' && message.turnId === payload.turnId;
        const shown = sessionStates.get(sid)?.messages.some(message => message.id === stored || sent(message));
        updateSessionState(sid, prev => ({
          ...prev,
          messages: prev.messages.some(message => message.id === stored)
            ? prev.messages.filter(message => !sent(message))
            : prev.messages.map(message => sent(message) ? { ...message, id: stored, turnId: undefined } : message),
        }));
        // An own one is missing when it still waited while an edit took the end of the chat.
        if (!shown || !ownTurnsRef.current.has(payload.turnId)) void loadSessionMessages(sid, true);
        break;
      }

      case 'chat.error': {
        // A refused turn may be the first indication of a raised protection level.
        if (sid && !payload.cancelled && sid === activeSessionId) void loadSessionMessages(sid, true);
        if (sid) void queryClient.invalidateQueries({ queryKey: guestLinksKey(sid) });
        // A kept message cancelled before it ran (deleted, or dropped by a
        // stop, here or in another tab): not the running turn's error, which goes on.
        const keptOnly = payload.cancelled === true && typeof payload.turnId === 'string' && keptTurnsRef.current.has(payload.turnId);
        if (keptOnly) {
          const turnId = payload.turnId as string;
          keptTurnsRef.current.delete(turnId);
          if (sid && deletedQueuedRef.current.delete(turnId)) {
            updateSessionState(sid, prev => ({ ...prev, messages: prev.messages.filter(m => !(m.role === 'user' && m.turnId === turnId)) }));
            break;
          }
        }
        const goesOn = keptOnly && !!sid && !!queues[sid]?.some(item => item.status === 'dispatching');
        if (sid && !keptOnly) settleRestarts(sid, payload);
        // A resend that was still in the queue: what ran before it goes on.
        const settled = settleResend(payload.turnId, String(payload.error ?? 'The turn failed.'));
        if (!settled && !goesOn && concernsThisTab(eventSessionId)) turnOver();
        if (!goesOn) setStreaming((prev) => (prev && prev.sessionId !== sid ? prev : null));
        // The voice hook unsticks itself from 'thinking' on isLoading's falling edge.
        if (sid) {
          updateSessionState(sid, (prev) => ({
            ...prev,
            messages: [...prev.messages, {
              id: `err-${event.id}`,
              role: 'assistant',
              activityOnly: true,
              content: `Error: ${String(payload.error ?? 'the turn failed')}`,
              timestamp: new Date(),
            }],
          }));
        }
        break;
      }

      case 'chat.message': {
        if (payload.injected === true) {
          // A message steered into the running turn. This tab sent it: it is
          // already on screen and joined a run — it doesn't start one.
          if (event.source === `steer:${gateway.getConnectionId()}`) {
            if (concernsThisTab(eventSessionId)) setIsLoading(loadingBeforeSendRef.current);
            // Promoted by the server (a message parked for a starting turn, S5 point 5).
            if (payload.promoted === true && sid && typeof payload.turnId === 'string') joinRunningTurn(sid, payload.turnId);
            break;
          }
        }
        // Another tab's steer, a side question's answer, or an in-app
        // delivery (`webchat:<you>`): show it in its session.
        const target = sid;
        if (!target || typeof payload.content !== 'string') break;
        // Another tab answered a view: the block shows that answer, fetched again.
        if (typeof payload.inlineUiAction?.blockId === 'string') refreshInlineUiBlock(target, payload.inlineUiAction.blockId);
        // A steer goes by its stored row: a turn that never reads it takes it back (S8).
        const shownId = payload.injected === true && typeof payload.messageId === 'string' ? payload.messageId : `gw-${event.id}`;
        updateSessionState(target, (prev) => ({
          ...prev,
          messages: prev.messages.some((m) => m.id === shownId) ? prev.messages : [...prev.messages, {
            id: shownId,
            role: payload.role === 'user' ? 'user' : 'assistant',
            content: payload.content,
            timestamp: new Date(event.timestamp),
            ...(isMonitorWake(payload.role, payload.content, payload.metadata?.trigger) && { monitorWake: true }),
            // Another tab's message from an interactive answer keeps its chip there too.
            ...((payload.inlineUiProvenance || payload.inlineUiAction) ? { fromInlineUi: true } : {}),
            ...(payload.inlineUiAction ? { inlineUiAction: payload.inlineUiAction } : {}),
          }],
        }));
        break;
      }

      case 'rootAgent.status':
        handleTurnEvent({ event: 'status_update', data: payload }, sid);
        break;

      // Steering v2 (S7): the caller's kept messages, and the root's receipts.
      case 'chat.queue.updated':
        if (sid && Array.isArray(payload.items)) {
          const items = payload.items as QueuedChatMessage[];
          showQueue(sid, items);
          setCannotSteer(prev => {
            const known = prev[sid];
            if (!known) return prev;
            return { ...prev, [sid]: Object.fromEntries(Object.entries(known).filter(([id]) => items.some(item => item.id === id))) };
          });
        }
        break;
      case 'chat.steering': {
        if (!sid) break;
        const receipts = receiptsOf(sid);
        const id = typeof payload.id === 'string' ? payload.id : undefined;
        const count = typeof payload.count === 'number' ? payload.count : undefined;
        if (payload.stage === 'submitted' && id) markSteers(sid, receipts.submitted(id, count ?? 1), { steerHanded: true });
        if (payload.stage === 'read') setSteerState(sid, receipts.read({ id, count }), 'read');
        if (payload.stage === 'returned') {
          // The turn ended without reading it (S8): it waits in the queue as
          // its own message. This tab's stays where it was typed, as a kept
          // one, and moves to the end when it starts; another tab's leaves.
          const turnId = typeof payload.turnId === 'string' ? payload.turnId : undefined;
          const messageId = typeof payload.messageId === 'string' ? payload.messageId : undefined;
          if (turnId) receipts.forget(turnId);
          const own = !!turnId && ownTurnsRef.current.has(turnId);
          if (own) keptTurnsRef.current.add(turnId);
          updateSessionState(sid, prev => ({ ...prev, messages: prev.messages.flatMap(m => {
            if (m.role !== 'user') return [m];
            if (own && m.turnId === turnId) return [{ ...m, steer: undefined, steerTurn: undefined }];
            return messageId && m.id === messageId ? [] : [m];
          }) }));
          const restarted = !!turnId && restartingRef.current.delete(turnId);
          if (own) noteInChat(sid, payload.first === true
            ? 'Stopped the running turn: your message runs next.'
            : restarted
              ? 'Stopped the running turn: your message is back in the queue.'
              : 'The turn ended before reading your steer: it is back in the queue and runs on its own.');
        }
        break;
      }
      case 'session.stopped':
        if (sid && stoppingRef.current === sid) {
          stoppingRef.current = null;
          restoreUnread(sid);
        }
        break;
      case 'agent.spawned':
        handleTurnEvent({ event: 'worker_spawned', data: payload }, sid);
        break;
      case 'agent.completed':
        handleTurnEvent({ event: 'worker_completed', data: payload }, sid);
        break;
      case 'pipeline.event':
        handleTurnEvent({ event: 'pipeline_event', data: payload }, sid);
        break;
      case 'chat.delta':
        handleAgentEvent({ event: 'thought', agentId: payload.agentId, data: { type: 'text_delta', delta: payload.delta, iteration: payload.iteration } }, sid);
        break;
      case 'agent.action':
        handleAgentEvent({ event: 'action', agentId: payload.agentId, data: payload }, sid);
        break;
      case 'agent.event':
        handleAgentEvent({ event: payload.agentEvent, agentId: payload.agentId, data: payload }, sid);
        break;

      default:
        if (event.type.startsWith('swarm.')) {
          handleSwarmEvent({ event: event.type, payload: event.payload, timestamp: event.timestamp }, eventSessionId);
        }
        break;
    }
  };

  const handleTurnEvent = (data: any, sessionId: string | null) => {
    if (!sessionId) return;
    // The status line is the open session's: another tab's turn leaves it be.
    const setTurnStatus = (message: string | null) => {
      if (concernsThisTab(sessionId)) setStatusMessage(message);
    };

    switch (data.event) {
      case 'status_update':
        if (data.data?.messageId && data.data?.message) {
          const update = data.data;
          updateSessionState(sessionId, prev => ({
            ...prev,
            messages: prev.messages.some(m => m.id === update.messageId) ? prev.messages : [...prev.messages, {
              id: update.messageId, content: update.message,
              // A line of Octipus itself, not a report of the agent.
              ...(update.role === 'system' ? { role: 'system' as const } : { role: 'assistant' as const, activityOnly: true }),
              timestamp: new Date(update.createdAt),
            }],
          }));
        } else setTurnStatus((data.data as any)?.message || null);
        break;

      case 'pipeline_event': {
        const pe = data.data as any;
        switch (pe.event) {
          case 'pipeline_created':
            setTurnStatus(`Pipeline "${pe.title}" started (${pe.stageCount} stages)`);
            break;
          case 'stage_started': {
            const stageNum = (pe.index ?? 0) + 1;
            setTurnStatus(`Stage ${stageNum}: ${pe.name}${pe.itemTitle ? ` — plan item "${pe.itemTitle}"` : ''}...`);
            // Stage messages are persisted to DB by the backend — reload to pick them up
            if (sessionId) void loadSessionMessages(sessionId, true);
            break;
          }
          case 'stage_completed': {
            const note = pe.note ? ` (${pe.note})` : '';
            setTurnStatus(`Stage "${pe.name}" completed${note}`);
            // Stage messages are persisted to DB by the backend — reload to pick them up
            if (sessionId) void loadSessionMessages(sessionId, true);
            break;
          }
          case 'plan_item_started':
            setTurnStatus(`Plan loop: next item "${pe.title}"${pe.remaining ? ` (${pe.remaining} more after this)` : ''}`);
            break;
          case 'plan_limit_reached':
            setTurnStatus(`Plan loop limit reached (${pe.maxItems}) — ${pe.skipped} item${pe.skipped === 1 ? '' : 's'} skipped`);
            if (sessionId) void loadSessionMessages(sessionId, true);
            break;
          case 'auto_approved':
            setTurnStatus(`Approved automatically at "${pe.name}" (no one was watching)`);
            if (sessionId) void loadSessionMessages(sessionId, true);
            break;
          case 'qa_retry': {
            setTurnStatus(`QA found issues — retrying implementation (attempt ${pe.attempt}/${pe.maxRetries})`);
            break;
          }
          case 'pipeline_completed':
            setTurnStatus(null);
            break;
          case 'pipeline_failed':
            // A run that could take no route out of a stage stopped short. It
            // used to arrive here as `pipeline_completed`, so the UI cleared
            // itself and the run read as a success.
            setTurnStatus(
              pe.stoppedAt
                ? `Pipeline stopped at "${pe.stoppedAt}" — no route left out of that stage`
                : 'Pipeline stopped before finishing',
            );
            break;
        }
        break;
      }

      case 'worker_spawned': {
        const d = data.data as any;
        const agentId = d.workerId || d.agentId;
        // Use client-receipt time, clamped to be after the latest user
        // message, so the worker indicator can't sort before the message
        // that triggered it due to clock skew.
        const clientNow = Date.now();
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const minStart = latestUserMessageTime(prev.messages) + 1;
          next.set(agentId, {
            id: agentId,
            role: d.role,
            // The turn's root agent. Carried explicitly since Phase 9: the root
            // runs as an ordinary role now, so `role === 'root'` no
            // longer tells the panel which entry is Octipus itself.
            root: d.root === true,
            model: d.model,
            status: 'running',
            toolCalls: [],
            startTime: Math.max(clientNow, minStart),
            parentAgentId: d.parentAgentId,
            stageName: d.stageName,
          });
          return { ...prev, trackedAgents: next };
        });
        break;
      }

      case 'worker_completed': {
        const d = data.data as any;
        const agentId = d.workerId;
        const workerStatus = d.status === 'failed' ? 'failed' : d.status === 'stopped' ? 'stopped' : 'completed';
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const existing = next.get(agentId);
          if (existing) {
            // Use server-reported durationMs to compute endTime so it freezes accurately
            const serverDuration = typeof d.durationMs === 'number' ? d.durationMs : undefined;
            const endTime = serverDuration != null
              ? existing.startTime + serverDuration
              : Date.now();
            next.set(agentId, {
              ...existing,
              status: workerStatus,
              endTime,
              durationMs: serverDuration ?? (Date.now() - existing.startTime),
              totalTokens: d.totalTokens,
              iterations: d.iterations,
              completionReason: d.completionReason,
              error: d.error,
              toolCalls: finalizePendingToolCalls(existing.toolCalls),
            });
          } else {
            // Agent wasn't tracked via worker_spawned (race condition or missed event)
            // Create a completed entry so the duration is still visible.
            // Use client time clamped to last user message to keep ordering sane.
            const now = Date.now();
            const minStart = latestUserMessageTime(prev.messages) + 1;
            const startTime = d.durationMs
              ? Math.max(now - d.durationMs, minStart)
              : Math.max(now, minStart);
            next.set(agentId, {
              id: agentId,
              role: d.role || 'unknown',
              model: d.model || '',
              status: workerStatus,
              toolCalls: [],
              startTime,
              endTime: Math.max(now, startTime),
              durationMs: d.durationMs ?? 0,
              totalTokens: d.totalTokens,
              iterations: d.iterations,
              completionReason: d.completionReason,
              error: d.error,
            });
          }
          return {
            ...prev,
            trackedAgents: next,
          };
        });
        break;
      }


    }
  };

  const handleAgentEvent = (data: any, sessionId: string | null) => {
    if (!sessionId) return;
    if (data.event === 'thought' && data.data?.type === 'text_delta' && typeof data.data.delta === 'string') {
      // Only the open session streams here: another tab's reply must not
      // replace this tab's streamed text.
      if (!concernsThisTab(sessionId)) return;
      const { delta, iteration } = data.data as { delta: string; iteration: number };
      // Same iteration: append. New iteration: keep the lead-in ("Let me check…")
      // visible above the continuation until the reply replaces the block.
      setStreaming((prev) => prev && prev.sessionId === sessionId
        ? { ...prev, iteration, text: prev.iteration === iteration ? prev.text + delta : `${prev.text.trimEnd()}\n\n${delta}` }
        : { sessionId, iteration, text: delta });
      return;
    }
    // Terminal lifecycle for a tracked agent — no more tool results are
    // coming, so stop any still-spinning tool rows (P1.5). Covers CLI agents
    // whose finalization arrives as an agent_event rather than a swarm event.
    if ((data.event === 'status_change' || data.event === 'complete') && data.agentId) {
      const status = (data.data as any)?.status as string | undefined;
      if (data.event === 'complete' || status === 'completed' || status === 'failed' || status === 'stopped') {
        updateSessionState(sessionId, (prev) => {
          const existing = prev.trackedAgents.get(data.agentId);
          if (!existing) return prev;
          const completionReason = (data.data as { completionReason?: AgentCompletionReason } | undefined)?.completionReason;
          const hasPendingTools = existing.toolCalls.some((tc) => !tc.status);
          if (!hasPendingTools && !completionReason) return prev;
          const next = new Map(prev.trackedAgents);
          next.set(data.agentId, {
            ...existing,
            completionReason: completionReason ?? existing.completionReason,
            toolCalls: hasPendingTools ? finalizePendingToolCalls(existing.toolCalls) : existing.toolCalls,
          });
          return { ...prev, trackedAgents: next };
        });
      }
      return;
    }
    if (data.event === 'action' && data.agentId) {
      const d = data.data as any;

      // Standard agent tool calls (array format)
      if (d?.toolCalls) {
        const toolCalls: ToolCallInfo[] = d.toolCalls.map((tc: any) => ({
          id: tc.id || Date.now().toString(),
          name: tc.name,
          argsSummary: tc.argsSummary,
          title: tc.title,
          input: tc.input,
        }));
        // File-change entries come from the dedicated `file_change` event
        // emitted by `tool-executor.ts` after a successful filesystem write.
        // Don't try to derive them from `argsSummary` here — the summary is
        // truncated to 120 chars with ", "-separated fields, so paths
        // containing spaces (e.g. "C:/Users/patri/Github Reps/…") get cut
        // off at the first space, which produced a phantom duplicate entry
        // like "C:/Users/patri/Github" sitting next to the real path.
        //
        // No "start" narration here: it produced a double-bubble per tool
        // (start + complete, often <200ms apart) and felt like noise.
        // The completion narration emitted from `tool_call_complete`
        // below is enough — it carries name + status + duration.
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const existing = next.get(data.agentId);
          if (existing) {
            next.set(data.agentId, {
              ...existing,
              toolCalls: [...existing.toolCalls, ...toolCalls],
            });
          }
          return { ...prev, trackedAgents: next };
        });
      }
      // CLI agent tool use (single tool format from cli_tool_use events).
      // The adapter now supplies a stable event id (Claude tool_use.id / codex
      // item.id), a human title, and authoritative file_change events — so we
      // no longer mint Date.now() ids, re-count iterations (server owns turns),
      // or re-derive file changes here.
      else if (d?.type === 'cli_tool_use' && d?.toolName) {
        const toolId = d.id ? String(d.id) : `cli-${data.agentId}-${Date.now()}-${Math.random().toString(36).slice(2, 6)}`;
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const existing = next.get(data.agentId);
          const newCall: ToolCallInfo = {
            id: toolId,
            name: String(d.toolName),
            title: typeof d.title === 'string' ? d.title : undefined,
            argsSummary: d.args ? JSON.stringify(d.args).slice(0, 80) : undefined,
          };
          if (existing) {
            next.set(data.agentId, { ...existing, toolCalls: [...existing.toolCalls, newCall] });
          } else {
            // Untracked agent — synthesize a running stub so the tool row shows
            // (mirrors the tool_call_complete stub path below).
            next.set(data.agentId, {
              id: data.agentId,
              role: 'unknown',
              model: '',
              status: 'running',
              toolCalls: [newCall],
              startTime: Date.now(),
            });
          }
          return { ...prev, trackedAgents: next };
        });
      }
      // CLI agent tool result — flip the matching row's status by id (C1/C9).
      else if (d?.type === 'cli_tool_result') {
        const toolId = d.id ? String(d.id) : undefined;
        const isError = Boolean(d.isError || d.error);
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const existing = next.get(data.agentId);
          if (!existing) return prev;
          let matched = false;
          const updatedCalls = existing.toolCalls.map((tc) => {
            if (toolId && tc.id === toolId) {
              matched = true;
              return {
                ...tc,
                status: isError ? 'error' : 'completed',
                resultPreview: typeof d.output === 'string' ? d.output.slice(0, 200) : tc.resultPreview,
                error: isError && typeof d.output === 'string' ? d.output.slice(0, 200) : tc.error,
              };
            }
            return tc;
          });
          // No matching start row (missing/late) — mark the most recent
          // still-pending row for this tool instead of dropping the result.
          if (!matched) {
            for (let i = updatedCalls.length - 1; i >= 0; i--) {
              if (!updatedCalls[i].status) {
                updatedCalls[i] = { ...updatedCalls[i], status: isError ? 'error' : 'completed' };
                break;
              }
            }
          }
          next.set(data.agentId, { ...existing, toolCalls: updatedCalls });
          return { ...prev, trackedAgents: next };
        });
      }
      // Phase 5: per-tool completion event — flip the tracked tool call
      // entry's status the moment the tool returns so the user sees live
      // progress instead of all tools turning "done" at end-of-batch.
      // If the event arrives before the matching `action` event (rare:
      // React batching could in theory reorder setState commits),
      // synthesize a placeholder so the completion isn't lost.
      else if (d?.type === 'tool_call_complete' && d?.toolCallId) {
        // Emit a transient completion narration so the user sees the
        // outcome ("data arm · read_file · 0.2s" or "data arm · bash
        // failed: timeout"). Role comes from the event payload — the
        // tool-executor stamps `this.context.role` on every emit so we
        // don't need to look it up in trackedAgents (which loses races
        // when several events fire faster than React's setState batches).
        const toolName = typeof d.name === 'string' ? d.name : '';
        // Human title from the work-stream renderer ("Wrote poem.md") — falls
        // back to the raw tool name so narration still reads sensibly.
        const toolLabel = typeof d.title === 'string' && d.title ? d.title : `\`${toolName}\``;
        const status = String(d.status ?? 'ok');
        const dur = typeof d.durationMs === 'number'
          ? ` · ${(d.durationMs / 1000).toFixed(d.durationMs >= 1000 ? 1 : 2)}s`
          : '';
        const err = typeof d.error === 'string' ? d.error : null;
        const completionRole = typeof d.role === 'string' && d.role ? d.role : 'unknown';
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.trackedAgents);
          const existing = next.get(data.agentId);
          const completionPatch = {
            status: String(d.status ?? 'ok'),
            durationMs: typeof d.durationMs === 'number' ? d.durationMs : undefined,
            resultPreview: typeof d.resultPreview === 'string' ? d.resultPreview : undefined,
            error: typeof d.error === 'string' ? d.error : undefined,
            title: typeof d.title === 'string' ? d.title : undefined,
            input: d.input as ToolInputPreview | undefined,
            result: d.result as ToolResultPreview | undefined,
          };
          if (!existing) {
            // Agent record not yet hydrated — stash the completion on a
            // stub so the eventual `action`/`swarm.node_spawned` arrival
            // can merge it. Stubs are harmless if abandoned.
            next.set(data.agentId, {
              id: data.agentId,
              role: 'unknown',
              model: '',
              status: 'running',
              toolCalls: [{
                id: String(d.toolCallId),
                name: typeof d.name === 'string' ? d.name : '',
                ...completionPatch,
              }],
              startTime: Date.now(),
            });
            return { ...prev, trackedAgents: next };
          }
          let matched = false;
          const updatedCalls = existing.toolCalls.map(tc => {
            if (tc.id === d.toolCallId) {
              matched = true;
              return { ...tc, ...completionPatch };
            }
            return tc;
          });
          // Completion came before the start emit landed in this map —
          // append a partial entry so we still surface the status.
          if (!matched) {
            updatedCalls.push({
              id: String(d.toolCallId),
              name: typeof d.name === 'string' ? d.name : '',
              ...completionPatch,
            });
          }
          next.set(data.agentId, { ...existing, toolCalls: updatedCalls });
          return { ...prev, trackedAgents: next };
        });
        if (toolName) {
          if (status === 'error' && err) {
            pushTransientNarration(sessionId, `${completionRole} arm · ${toolLabel} failed: ${err}`);
          } else if (status === 'cancelled') {
            pushTransientNarration(sessionId, `${completionRole} arm · ${toolLabel} cancelled`);
          } else {
            pushTransientNarration(sessionId, `${completionRole} arm · ${toolLabel}${dur}`);
          }
        }
      }
      // File change events from built-in filesystem tools
      else if (d?.type === 'file_change' && d?.path) {
        updateSessionState(sessionId, (prev) => ({
          ...prev,
          fileChanges: [...prev.fileChanges, {
            path: String(d.path),
            action: String(d.action || 'write'),
            agentId: data.agentId,
            agentRole: String(d.agentRole || 'unknown'),
            timestamp: new Date().toISOString(),
            content: d.content as string | undefined,
            oldContent: d.oldContent as string | undefined,
          }],
        }));
      }
    }
  };

  // Session management
  const handleCreateSession = async (opts: NewSessionOptions) => {
    if (creatingSession.current || workspaceLoading || remoteWorkspace || switchingWorkspace || !paneVisible || !visibleCurrentPane()) return;
    const creatingWorkspace = workspaceId;
    if (api.getWorkspaceId() !== creatingWorkspace) return;
    const revision = destinationRef.current.revision;
    creatingSession.current = true;
    try {
      const result = await createSession(opts);
      if (result?.id) void queryClient.invalidateQueries({
        queryKey: launcherSessionsKey(creatingWorkspace),
        refetchType: api.getWorkspaceId() === creatingWorkspace ? 'active' : 'none',
      });
      if (result?.id && api.getWorkspaceId() === creatingWorkspace
        && destinationRef.current.revision === revision && visibleCurrentPane()) {
        const item: SessionInfo = {
          id: result.id,
          title: result.title,
          updatedAt: result.updatedAt || new Date().toISOString(),
          messageCount: 0,
          tokenCount: 0,
          status: 'active',
          devMode: opts.devMode,
          projectName: opts.projectName,
        };
        ownSessionsRef.current.add(item.id);
        setPendingDraft(item.id);
        selectionVersion.current++;
        setSessions(prev => [item, ...prev]);
        setSelectionWorkspaceId(creatingWorkspace);
        setActiveSessionId(item.id);
        writeSession(item.id);
        updateSessionState(item.id, () => newSessionState());
        setIsLoading(false);
        setStatusMessage(null);
        setStreaming(null);
      }
    } catch (error) {
      console.error('Failed to create session:', error);
    } finally {
      creatingSession.current = false;
      setShowNewSessionDialog(false);
    }
  };

  const branching = useRef(false);
  /** A new chat with this one's conversation up to `message`, which opens unless the person went elsewhere. */
  const branchFrom = async (message: ChatMessageData) => {
    const sid = activeSessionId;
    if (!sid || branching.current || !destinationReady || !visibleCurrentPane()) return;
    const branchWorkspace = workspaceId;
    const revision = destinationRef.current.revision;
    branching.current = true;
    try {
      const messageId = isStoredMessageId(message.id) ? message.id : await storedAnswerId(sid, message);
      const created = await api.post<{ id: string; title: string | null; updatedAt: string; messageCount: number; context?: { devMode?: boolean; projectName?: string } }>(
        `/sessions/${sid}/branch`, { messageId });
      void queryClient.invalidateQueries({
        queryKey: launcherSessionsKey(branchWorkspace),
        refetchType: api.getWorkspaceId() === branchWorkspace ? 'active' : 'none',
      });
      if (api.getWorkspaceId() !== branchWorkspace || destinationRef.current.revision !== revision || !visibleCurrentPane()) return;
      ownSessionsRef.current.add(created.id);
      setSessions(prev => [{
        id: created.id,
        title: created.title || 'New Chat',
        updatedAt: created.updatedAt,
        messageCount: created.messageCount,
        tokenCount: 0,
        status: 'active',
        devMode: created.context?.devMode,
        projectName: created.context?.projectName,
      }, ...prev]);
      activateSession(created.id, true);
    } catch (error) {
      noteInChat(sid, `Could not branch: ${error instanceof Error ? error.message : String(error)}`);
    } finally {
      branching.current = false;
    }
  };
  const branchRef = useRef(branchFrom);
  useEffect(() => { branchRef.current = branchFrom; });
  const onBranch = useCallback((message: ChatMessageData) => { void branchRef.current(message); }, []);

  /** Stop & send for this tab's steer still unread (S4 step 4): only when asked. */
  const stopAndSendSteer = (message: ChatMessageData) => {
    const sessionId = activeSessionId;
    const turnId = message.steerTurn;
    if (!sessionId || !turnId) return;
    restartingRef.current.add(turnId);
    markSteers(sessionId, [turnId], { steerStopping: true });
    if (!gateway.send({ type: 'chat.steer.restart', sessionId, turnId })) {
      restartingRef.current.delete(turnId);
      markSteers(sessionId, [turnId], { steerStopping: false });
      noteInChat(sessionId, 'Not connected. Nothing was stopped.');
    }
  };
  const stopAndSendRef = useRef(stopAndSendSteer);
  useEffect(() => { stopAndSendRef.current = stopAndSendSteer; });
  const onStopAndSend = useCallback((message: ChatMessageData) => stopAndSendRef.current(message), []);

  // The launcher opens the draft flow by route. Session windows have no
  // embedded navigation, and pane URL changes select only this conversation.
  useEffect(() => {
    if (!mounted || remoteWorkspace || newSessionParam !== '1') return;
    selectionVersion.current++;
    if (pendingDraft) {
      activateSession(pendingDraft, true);
      return;
    }
    if (!creatingSession.current) setShowNewSessionDialog(true);
    writeSession(null);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mounted, newSessionParam, pendingDraft, remoteWorkspace]);

  useEffect(() => {
    if (mounted && sessionParam && newSessionParam !== '1' && sessionParam !== activeSessionId) activateSession(sessionParam);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionParam, newSessionParam]);

  /**
   * What the server would refuse, said before sending: a message over the
   * length limit is refused, and a frame over the size cap closes the socket.
   */
  const unsendable = (text: string, frame: ClientMessage): string | null => text.length > CHAT_MESSAGE_MAX_CHARS
    ? `it is ${text.length.toLocaleString()} characters and the limit is ${CHAT_MESSAGE_MAX_CHARS.toLocaleString()}. Shorten it, or attach the text as a file.`
    : gateway.frameTooLarge(frame);

  /** This tab waits for `turnId`, a message or an edited one, from now on. */
  const beginSend = (sid: string, turnId: string) => {
    // Still waiting for the last send's answer: what ran before that one counts.
    if (!unansweredSendRef.current) {
      loadingBeforeSendRef.current = isLoading;
      busyBeforeSendRef.current = ['working', 'queued'].includes(activityBySession[sid]?.status ?? '');
    }
    unansweredSendRef.current = turnId;
    changeActivity(sid, previous => previous?.status === 'queued' ? previous : { ...previous, status: 'working', detail: undefined });
    setIsLoading(true);
  };

  /**
   * Edit and resend: `text`, with the files of `message`, in its place. The
   * transcript changes when the server says so (`handleRewound`); until then,
   * or when it refuses, the text stays in the editor. Over the gateway only.
   */
  const resendMessage: ResendMessage = async (message, text) => {
    const sid = activeSessionId;
    if (!sid || !destinationReady || !visibleCurrentPane()) return 'This conversation is not ready yet. Try again.';
    if (pendingResendRef.current) return 'Another message is being replaced.';
    if (text.startsWith('/')) return 'A command cannot take the place of a message.';
    const files = message.attachments ?? [];
    const content = text || attachmentsText(files);
    const turnId = randomId();
    const frame: ClientMessage = {
      type: 'chat.send',
      sessionId: sid,
      content,
      turnId,
      replaces: message.id,
      ...(files.length ? { fileRefs: files.map(file => ({ path: file.path })) } : {}),
      ...(outputMode === 'auto' ? {} : { outputMode: outputMode === 'chat' ? 'inline' : 'file' }),
      renders: ['inline_ui', 'skill_nudge'],
    };
    const refusal = unsendable(content, frame);
    if (refusal) return `Not sent: ${refusal}`;
    if (!gateway.send(frame)) return 'Not connected. Your message was not sent.';
    beginSend(sid, turnId);
    pendingSendRef.current = { sid, turnId };
    return new Promise<string | undefined>(done => {
      pendingResendRef.current = {
        sid, turnId, done,
        message: { id: Date.now().toString(), turnId, role: 'user', content, timestamp: new Date(), ...(files.length ? { attachments: files } : {}) },
      };
    });
  };
  const resendRef = useRef(resendMessage);
  useEffect(() => { resendRef.current = resendMessage; });
  const onResend = useCallback<ResendMessage>((message, text) => resendRef.current(message, text), []);
  /** Try again: the same message in its own place. There is no editor to say why it was not sent, so the chat does. */
  const onRetry = useCallback((question: ChatMessageData) => {
    const sid = destinationRef.current.activeSessionId;
    void resendRef.current(question, question.content).then(refused => {
      if (refused && sid) noteInChat(sid, `Could not try again: ${refused}`);
    });
  }, [noteInChat]);

  // Send message
  /**
   * `inlineUiAction`: a view's answer (docs/plans/inline-ui-views-spec.md §4).
   * It goes over the gateway only — the REST fallback has no `inlineUi` — and
   * `sent` / `notSent` / `refused` tell the block what became of it.
   */
  const sendMessage = async (userInput: string, attachments?: Attachment[], options?: {
    spoken?: boolean;
    inlineUiProvenance?: string;
    attachmentProtectionLevel?: 1 | 2 | 3 | 4;
    onUnsent?: () => void;
    inlineUiAction?: { action: InlineUiSendAction; sent: () => void; notSent: (reason: string) => void; refused: (reason: string) => void };
    /** While a turn runs: steer it or queue after it (S7). */
    followUp?: FollowUpMode;
  }) => {
    const sid = activeSessionId;
    const origin = destinationRef.current;
    const sameDestination = () => api.getWorkspaceId() === origin.workspaceId
      && destinationRef.current.activeSessionId === sid;
    const canDispatch = () => sameDestination() && destinationRef.current.destinationReady
      && destinationRef.current.paneVisible && destinationRef.current.revision === origin.revision && visibleCurrentPane();
    const cancelSend = () => {
      options?.onUnsent?.();
      options?.inlineUiAction?.notSent('This conversation changed before your answer could be sent.');
    };
    if (!sid || !canDispatch()) {
      cancelSend();
      return;
    }
    if (sid === companionSessionId && !attachments?.length && !options?.inlineUiAction &&
        !options?.inlineUiProvenance && !options?.followUp && openCompanionPage(userInput)) return;
    // `/btw <question>` is answered beside the conversation and starts no turn.
    const aside = /^\/btw(?:\s+([\s\S]*))?$/.exec(userInput);
    if (aside) {
      const question = aside[1]?.trim() ?? '';
      const show = (answer: string | null) => setSideAnswers(previous => ({ ...previous, [sid]: { question, answer } }));
      const refusal = !question ? 'Type your question after /btw.'
        : attachments?.length ? 'A side question takes no files.'
          : gateway.send({ type: 'chat.interject', sessionId: sid, content: question, aside: true }) ? null : 'Not connected.';
      show(refusal);
      // The draft stays, so nothing typed or attached is lost.
      if (refusal) options?.onUnsent?.();
      return;
    }

    // Snapshot edit-and-continue attachments for this turn; cleared once sent.
    let fileRefs: Array<{ path: string; version?: string; protectionLevel?: 1 | 2 | 3 | 4 }> | undefined = attachedFiles.length ? attachedFiles : undefined;
    let sentFiles: UserAttachment[] = attachedFiles.map(file => attachmentOf(file.path));
    // Chat/work split override: 'auto' → no override (heuristic decides).
    const outputModeOverride = outputMode === 'auto' ? undefined : outputMode === 'chat' ? 'inline' : 'file';

    if (attachments?.length) {
      try {
        if (attachments.length + (fileRefs?.length ?? 0) > 10) throw new Error('Attach at most 10 files per message.');
        const result = await api.upload<{ uploaded: Array<{ path: string; name: string; mimeType?: string; size?: number }> }>(
          `/sessions/${sid}/attachments`, attachments.map(attachment => attachment.file));
        if (!canDispatch()) { cancelSend(); return; }
        fileRefs = [...(fileRefs ?? []), ...result.uploaded.map(file => ({ path: file.path }))];
        sentFiles = [...sentFiles, ...result.uploaded.map(file => attachmentOf(file.path, file))];
      } catch (error) {
        // The text and files go back to the composer, whatever went wrong.
        cancelSend();
        if (!canDispatch()) return;
        updateSessionState(sid, prev => ({ ...prev, messages: [...prev.messages, {
          id: Date.now().toString(), role: 'system', content: `Attachment upload failed: ${error instanceof Error ? error.message : String(error)}. Your message and files are back in the composer.`, timestamp: new Date(),
        }] }));
        return;
      }
    }

    if (fileRefs?.length && options?.attachmentProtectionLevel !== undefined) {
      fileRefs = fileRefs.map(file => ({ ...file, protectionLevel: options.attachmentProtectionLevel }));
    }

    // The server takes no empty message: one made only of files names them.
    if (!userInput && sentFiles.length) userInput = attachmentsText(sentFiles);

    const turnId = randomId();
    ownTurnsRef.current.add(turnId);
    const userMessage: ChatMessageData = {
      id: Date.now().toString(),
      turnId,
      role: 'user',
      content: userInput,
      timestamp: new Date(),
      ...(sentFiles.length ? { attachments: sentFiles } : {}),
      ...(options?.inlineUiProvenance ? { fromInlineUi: true } : {}),
      ...(options?.inlineUiAction ? { inlineUiAction: { blockId: options.inlineUiAction.action.blockId, name: options.inlineUiAction.action.name, context: options.inlineUiAction.action.context } } : {}),
    };
    // What happened to this session's interactive answers since the last
    // message rides along with this one (ids and enums only).
    const inlineUiReports = inlineUiReportsRef.current.get(sid) ?? [];
    inlineUiReportsRef.current.delete(sid);
    const inlineUiAction = options?.inlineUiAction?.action;

    updateSessionState(sid, (prev) => ({
      ...prev,
      messages: [...prev.messages, userMessage],
      // Keep trackedAgents/teams from prior turns visible — they're part of
      // this session's history. Clearing them here caused a vanish/restore
      // flicker when the 10s poll later re-hydrated them from the DB.
    }));

    const frame: ClientMessage = {
      type: 'chat.send',
      sessionId: sid,
      content: userInput,
      turnId,
      // A session the server has not seen yet is created in this workspace.
      ...(activeWorkspace ? { workspaceId: activeWorkspace.id } : {}),
      ...(fileRefs ? { fileRefs } : {}),
      ...(outputModeOverride ? { outputMode: outputModeOverride } : {}),
      ...(sendModeOf(options?.followUp) ? { mode: sendModeOf(options?.followUp) } : {}),
      // Said aloud in a voice conversation: the server speaks the reply, and
      // the turn answers the way it would be said.
      ...(options?.spoken ? { spoken: true } : {}),
      // This client renders interactive answers (D14) and the offer to
      // distil a finished run into a skill.
      renders: ['inline_ui', 'skill_nudge'],
      ...(inlineUiReports.length || options?.inlineUiProvenance || inlineUiAction
        ? { inlineUi: {
          ...(inlineUiReports.length ? { reports: inlineUiReports } : {}),
          ...(options?.inlineUiProvenance ? { provenance: { inlineUiId: options.inlineUiProvenance } } : {}),
          ...(inlineUiAction ? { action: { blockId: inlineUiAction.blockId, name: inlineUiAction.name, componentId: inlineUiAction.componentId, context: inlineUiAction.context, ...(inlineUiAction.data ? { data: inlineUiAction.data } : {}) } } : {}),
        } }
        : {}),
    };
    const refusal = unsendable(userInput, frame);
    if (refusal) {
      const refusedSid = sid;
      updateSessionState(refusedSid, (prev) => ({
        ...prev,
        messages: [...prev.messages, {
          id: `refused-${Date.now()}`,
          role: 'system',
          content: `Message not sent: ${refusal}`,
          timestamp: new Date(),
        }],
      }));
      options?.inlineUiAction?.notSent(`Your answer was not sent: ${refusal}`);
      return;
    }

    beginSend(sid, turnId);

    // The gateway is the primary transport. Not signed in yet (reconnecting)
    // → wait up to 10 s for it, then send. This avoids a race where we fall
    // back to REST mid-connect, fire a 30 s+ root agent request against a
    // proxy with a shorter timeout, and see a transient "Request failed" pop
    // up while the real answer is still streaming in over the connection that
    // finally came back. Every tab of this user sees the turn's events.
    const chatSend = () => {
      if (!canDispatch()) return false;
      pendingSendRef.current = { sid, turnId };
      if (gateway.send(frame)) return true;
      pendingSendRef.current = null;
      return false;
    };
    if (gatewayStatus !== 'too_many_tabs' && (chatSend() || ((await gateway.whenConnected(10_000)) && chatSend()))) {
      if (fileRefs) setAttachedFiles([]);
      if (options?.inlineUiAction) {
        pendingActionRef.current = { sid, refused: options.inlineUiAction.refused };
        options.inlineUiAction.sent();
      }
      return;
    }

    if (!canDispatch()) {
      if (api.getWorkspaceId() === origin.workspaceId && paneRoot.current?.isConnected) {
        updateSessionState(sid, previous => ({ ...previous, messages: previous.messages.filter(message => message !== userMessage) }));
        if (inlineUiReports.length) inlineUiReportsRef.current.set(sid, [...inlineUiReports, ...(inlineUiReportsRef.current.get(sid) ?? [])]);
        if (sameDestination()) {
          setIsLoading(isLoading);
          changeActivity(sid, () => activityBySession[sid]);
        }
      }
      cancelSend();
      return;
    }

    // REST fallback (gateway unavailable). It declares no `renders` (the tab
    // cannot hear the turn's events), and carries no interactive-answer
    // reports: they wait for the next message sent over the gateway. An action
    // that needs approval is asked and waits, as in any chat turn: this tab
    // shows the question once its gateway is back, other clients at once.
    if (inlineUiReports.length) inlineUiReportsRef.current.set(sid, [...inlineUiReports, ...(inlineUiReportsRef.current.get(sid) ?? [])]);
    // A view's answer cannot go over REST: it stays on the block, editable, and says so.
    if (options?.inlineUiAction) {
      const failedSid = sid;
      updateSessionState(failedSid, (prev) => ({ ...prev, messages: prev.messages.filter((m) => m !== userMessage) }));
      setIsLoading(loadingBeforeSendRef.current);
      options.inlineUiAction.notSent('Not connected — your answer was not sent.');
      return;
    }
    try {
      restSendsRef.current.set(turnId, sid);
      const result = await api.post<{
        response: string;
        messageId?: string;
        control?: boolean;
        outcome?: string;
        notStarted?: boolean;
        sessionId: string;
        agentId?: string;
        classification?: { type: string };
        metadata?: MessageMetadata;
        media?: unknown;
        apps?: unknown;
      }>('/chat', { message: userInput, sessionId: sid, fileRefs, outputMode: outputModeOverride, turnId })
        .finally(() => restSendsRef.current.delete(turnId));
      if (api.getWorkspaceId() !== origin.workspaceId) return;
      if (fileRefs) setAttachedFiles([]);

      const responseSid = result.sessionId || sid;
      if (responseSid) {
        clearPendingDraft(responseSid);
        if (replacedTurnsRef.current.has(turnId)) return;
        if (!result.control) changeActivity(responseSid, () => responseActivity(result));
      }
      if (responseSid) {
        // The gateway may be back since, and have brought it already.
        addReply(responseSid, result, turnId);
      }
      if (result.control) {
        if (responseSid && turnId === unansweredSendRef.current) commandAnswered(responseSid, result);
        return;
      }
    } catch (error) {
      // The REST `/chat` request often races a reconnecting gateway. If it
      // came back online between our `sendMessage()` entry and the REST
      // failure, the agent is already running and will deliver its answer
      // over it — surfacing a scary "backend is running?" toast in that case
      // just confuses the user.
      //
      // Two-stage suppression:
      //   1. Wait up to 2500ms for the WS to reconnect (initial backoff is
      //      1000ms, handshake adds ~200–500ms, plus slack for slow networks).
      //   2. If WS still hasn't recovered, probe /health. A 200 means the
      //      backend is reachable and the REST failure was a transient
      //      proxy/timeout issue — the WS will deliver the real answer when
      //      it reconnects, so swallow the toast.
      const wsAlive = await gateway.whenConnected(2500);

      let backendReachable = wsAlive;
      if (!backendReachable) {
        try {
          const res = await fetch(`${getApiUrl()}/health`, {
            method: 'GET',
            signal: AbortSignal.timeout(1500),
          });
          backendReachable = res.ok;
        } catch {
          backendReachable = false;
        }
      }

      if (api.getWorkspaceId() !== origin.workspaceId || replacedTurnsRef.current.has(turnId)) return;
      if (!backendReachable) {
        changeActivity(sid, () => ({ status: 'failed', detail: (error as Error).message }));
        updateSessionState(sid, (prev) => ({
          ...prev,
          messages: [...prev.messages, {
            id: (Date.now() + 1).toString(),
            role: 'assistant',
            content: `Error: ${(error as Error).message}. Make sure Octipus backend is running.`,
            timestamp: new Date(),
          }],
        }));
      }
    }

    if (sameDestination()) {
      unansweredSendRef.current = null;
      turnOver();
    }
  };

  // Whether the server can hear (a speech-to-text engine is bound and runs):
  // the conversation toggle and server-side dictation are offered only then.
  useEffect(() => {
    api
      .get<VoiceStatus>('/voice/status')
      .then((s) => setVoiceAvailable(!!s?.sttAvailable))
      // 404: the Voice module is off, so the server cannot hear. Any other
      // failure leaves it unknown: no microphone control is offered then.
      .catch((error: unknown) => {
        if (error instanceof ApiError && error.status === 404) setVoiceAvailable(false);
        else console.warn('Voice: could not read whether the server can hear; dictation and voice conversation stay hidden', error);
      });
  }, []);

  // Voice conversation (hands-free): the server hears the microphone and
  // sends each finished turn back as text; it goes through sendMessage like a
  // typed message (so agents spawn as usual), marked `spoken`. The server
  // speaks the reply through the same socket: nothing is synthesised here.
  // The socket belongs to one chat, so the conversation needs an open one.
  const voiceActive = realtimeMode && paneVisible && destinationReady;
  const realtime = useVoiceRealtime({
    enabled: voiceActive,
    sessionId: activeSessionId,
    isTurnActive: isLoading,
    onUtterance: (text) => sendMessage(text, undefined, { spoken: true }),
  });

  // The conversation could not go on (the microphone, the connection): the
  // toggle is off again, and what went wrong stays on screen.
  useEffect(() => {
    if (voiceActive && realtime.error && realtime.state === 'idle') {
      setVoiceStartError(realtime.error);
      setRealtimeMode(false);
    }
  }, [voiceActive, realtime.error, realtime.state]);

  const toggleRealtimeMode = () => {
    if (!paneVisible || !destinationReady || !visibleCurrentPane()) return;
    setVoiceStartError(null);
    setRealtimeMode(value => !value);
  };

  // Tell the backend which session should receive voice playback events. On a
  // session switch, turn voice OFF for the previous session first so its flag
  // isn't left set in the root agent. Only a session this tab turned on is
  // ever turned off: a tab without voice must not end another tab's.
  // Re-sent after a reconnect: the server clears a connection's voice mode
  // when the connection closes.
  const prevVoiceSessionRef = useRef<string | null>(null);
  useEffect(() => {
    if (gatewayStatus !== 'connected') return;
    const prev = prevVoiceSessionRef.current;
    if (prev && (prev !== activeSessionId || !voiceActive)) {
      gateway.send({ type: 'voice.set', on: false, sessionId: prev });
    }
    if (voiceActive && activeSessionId) {
      gateway.send({ type: 'voice.set', on: true, sessionId: activeSessionId });
    }
    prevVoiceSessionRef.current = voiceActive ? activeSessionId : null;
  }, [gateway, gatewayStatus, voiceActive, activeSessionId]);
  useEffect(() => () => {
    const sessionId = prevVoiceSessionRef.current;
    if (sessionId) gateway.send({ type: 'voice.set', on: false, sessionId });
  }, [gateway]);

  const restarting = useRestarting(activeSessionId);
  const previousCompanion = activeState?.previousCompanion || activeRecord?.previousCompanion;
  const isCompanionChat = !!companionSessionId && activeSessionId === companionSessionId;
  const activeSessionTitle = previousCompanion ? 'Previous Companion chat' : isCompanionChat ? 'Companion chat' : activeSessionId
    ? activeRecord?.title || 'Untitled work'
    : 'Choose a conversation';

  const tool = toolSelection?.sessionId === activeSessionId ? toolSelection.tool : null;

  function openTools(tool: SessionTool, opener: HTMLElement | null = null) {
    if (!activeSessionId) return;
    toolsOpener.current = opener;
    setToolSelection({ sessionId: activeSessionId, tool });
  }

  function closeTools() {
    setToolSelection(null);
    requestAnimationFrame(() => {
      // The user may already have focused the composer after dismissing the dialog.
      if (document.activeElement !== document.body) return;
      const opener = toolsOpener.current;
      (opener?.isConnected ? opener : toolsButton.current)?.focus();
    });
  }

  function openFileFromTools(path: string) {
    closeTools();
    setOpenFilePath(path);
  }

  useEffect(() => {
    if (!destinationReady || !activeSessionId || activeSessionId !== sessionParam || requestedTool !== 'plan') return;
    openTools('plan');
    const next = new URLSearchParams(search);
    next.delete('tool');
    router.replace(`/chat?${next}`);
  // React only needs to open the plan when its route explicitly requests it.
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeSessionId, destinationReady, requestedTool, sessionParam]);

  // A link's text goes into the composer of the conversation it opened, once,
  // and leaves the address so that a reload does not add it again.
  const insertedLink = useRef<string | null>(null);
  useEffect(() => {
    if (linkPrompt === null && linkSkill === null && linkRole === null) { insertedLink.current = null; return; }
    if (!destinationReady || !activeSessionId || activeSessionId !== sessionParam || showNewSessionDialog || !composerRef.current) return;
    const key = JSON.stringify([activeSessionId, linkPrompt, linkSkill, linkRole]);
    if (insertedLink.current === key) return;
    insertedLink.current = key;
    const draft = linkDraft(linkPrompt, linkSkill, linkRole);
    if (draft) composerRef.current.insertLink(draft);
    const next = new URLSearchParams(search);
    next.delete('prompt');
    next.delete('skill');
    next.delete('role');
    router.replace(`/chat?${next}`);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeSessionId, destinationReady, linkPrompt, linkRole, linkSkill, sessionParam, showNewSessionDialog]);

  // A link to a message (a search result) opens the transcript there: like a
  // kept reading position, it loads older pages until the message is shown.
  const [linked, setLinked] = useState<{ sessionId: string; messageId: string; jump: number } | null>(null);
  useEffect(() => {
    if (linkMessage === null || !destinationReady || !activeSessionId || activeSessionId !== sessionParam || positions === NO_TRANSCRIPT_POSITIONS) return;
    // An answer that arrived live is shown under an id of its own.
    const messageId = sessionStates.get(activeSessionId)?.messages.find(message => message.messageId === linkMessage)?.id ?? linkMessage;
    positions.set(activeSessionId, { top: 0, following: false, anchor: { id: messageId, offset: 48 } });
    setLinked(previous => ({ sessionId: activeSessionId, messageId, jump: (previous?.jump ?? 0) + 1 }));
    const next = new URLSearchParams(search);
    next.delete('message');
    router.replace(`/chat?${next}`);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeSessionId, destinationReady, linkMessage, sessionParam, positions]);
  const linkedHere = linked && linked.sessionId === activeSessionId ? linked : null;

  // Interactive answers of the open conversation (src/shared/inline-ui):
  // how a block is fetched, and what its buttons do. Stable across renders
  // (the handlers read the latest `sendMessage` through a ref).
  const sendMessageRef = useRef(sendMessage);
  useEffect(() => { sendMessageRef.current = sendMessage; });
  const artifactsOn = usePageOn()('/artifacts');
  const voiceOn = useModuleOn('voice');
  // Voice switched off while a conversation was open: leave voice mode.
  useEffect(() => { if (!voiceOn) setRealtimeMode(false); }, [voiceOn]);
  const { data: me } = useQuery({
    queryKey: ['impersonation-banner', 'me'],
    queryFn: () => api.get<{ actorUserId?: string | null }>('/auth/me'),
    staleTime: 30_000,
  });
  const impersonating = !!me?.actorUserId;
  const selfChanges = useSelfChanges(activeSessionId);
  const inlineUiHost = useMemo<InlineUiHost | null>(() => {
    if (!activeSessionId) return null;
    const sid = activeSessionId;
    return {
      key: sid,
      fetchBlock: async (id) => (await api.get<{ block: InlineUiBlockData }>(`/sessions/${sid}/inline-ui/${id}`)).block,
      shared: false,
      isLive: (id) => liveInlineUiRef.current.has(id),
      impersonating,
      report: (report) => {
        const list = inlineUiReportsRef.current.get(sid) ?? [];
        if (list.length < 20 && !list.some((r) => r.id === report.id && r.outcome === report.outcome)) {
          inlineUiReportsRef.current.set(sid, [...list, report]);
        }
      },
      sendSuggestion: impersonating ? undefined : (text, blockId) => { void sendMessageRef.current(text, undefined, { inlineUiProvenance: blockId }); },
      editSuggestion: impersonating ? undefined : (text, blockId) => composerRef.current?.insertDraft(text, { inlineUiId: blockId }),
      appendToComposer: impersonating ? undefined : (text) => composerRef.current?.appendText(text),
      // A view's answer: sent at once (steering a running turn, like a suggestion's Send).
      sendAction: impersonating ? undefined : (action, onRefused) => new Promise<void>((resolve, reject) => {
        sendMessageRef.current(action.text, undefined, {
          inlineUiProvenance: action.blockId,
          inlineUiAction: { action, sent: resolve, notSent: (reason) => reject(new Error(reason)), refused: onRefused },
        }).catch(reject);
      }),
      busy: isLoading,
      // Only while the `artifacts` module is on (docs/MODULES.md).
      saveAsArtifact: !artifactsOn ? undefined : async (blockId, input) => {
        const res = await api.post<{ appUrl: string; warnings: string[] }>(`/sessions/${sid}/inline-ui/${blockId}/promote`, input);
        return { appUrl: res.appUrl, warnings: res.warnings ?? [] };
      },
    };
  }, [activeSessionId, impersonating, isLoading, artifactsOn]);

  const headerContent = <>
    <h1 className="min-w-0 flex-1 truncate text-base font-semibold" data-testid="current-session-title" title={activeSessionTitle}>
        {activeSessionTitle}
    </h1>
    {destinationReady && guestsWaiting > 0 && <button type="button" data-testid="guest-messages-waiting"
        className="flex items-center gap-1 rounded-full bg-primary/10 px-3 py-1 text-xs font-medium text-primary hover:bg-primary/15"
        onClick={event => openTools('guests', event.currentTarget)}>
        <MessageSquareQuote size={14} aria-hidden />{guestsWaiting === 1 ? '1 guest message' : `${guestsWaiting} guest messages`}
      </button>}
    {destinationReady && <PaneControl ref={toolsButton} aria-label="Session tools" aria-haspopup="dialog"
        aria-expanded={!!tool} className="rounded-md p-2 text-on-surface-variant hover:bg-surface-container-high"
        onClick={event => openTools('activity', event.currentTarget)}><Ellipsis size={18} aria-hidden /></PaneControl>}
  </>;

  return (
    <div ref={paneRoot} className="@container/workspace-chat workspace-chat relative flex h-full" data-chat-session={activeSessionId ?? undefined}>
      {sessionListError && <div role="status" className="absolute z-20 bottom-2 left-2 rounded border border-warning bg-surface p-3 text-sm">
        Sessions unavailable. {sessionListError} <button className="underline" onClick={() => void loadSessions()}>Retry sessions</button>
      </div>}
      {/* New session dialog */}
      <NewSessionDialog
        key={workspaceId}
        open={showNewSessionDialog && paneVisible && !switchingWorkspace && !remoteWorkspace}
        onClose={() => {
          setShowNewSessionDialog(false);
          // A link whose chat was not made must not land in the next one opened.
          if (linkPrompt !== null || linkSkill !== null || linkRole !== null) {
            const next = new URLSearchParams(search);
            for (const key of ['new', 'prompt', 'skill', 'role']) next.delete(key);
            router.replace(next.size ? `/chat?${next}` : '/chat');
          }
        }}
        onCreate={handleCreateSession}
      />

      <div className="@container/chat flex min-h-0 min-w-0 flex-1 flex-col">
        {headerSlot ? createPortal(headerContent, headerSlot) : (
          <header className="flex shrink-0 items-center gap-2 border-b border-outline-variant/60 px-4 py-2" aria-label="Conversation header">
            {headerContent}
          </header>
        )}
        {activeSessionId && historyErrors[activeSessionId] && <div role="status" data-testid="chat-sync-status"
          className="mx-4 my-2 rounded border border-outline-variant/30 bg-surface-container px-3 py-2 text-xs text-on-surface-variant">
          <p>{historyErrors[activeSessionId]}</p>
          <button disabled={historyErrors[activeSessionId].startsWith('Chat sync is taking a short pause')}
            className="mt-1 text-primary underline disabled:opacity-50" onClick={() => void loadSessionMessages(activeSessionId)}>Retry sync</button>
        </div>}
        {activeSessionId && (
          <ChatActivityStrip
            key={activeSessionId}
            sessionId={activeSessionId}
            connected={connectionStatus === 'connected'}
            loading={isLoading}
            statusMessage={statusMessage}
            listening={voiceActive && realtime.state === 'listening'}
            agents={trackedAgents}
            activity={activityBySession[activeSessionId]}
            requests={activityRequests}
            onReview={reviewActiveRequest}
            watchMonitors={paneVisible && destinationReady && tool !== 'monitor'}
            onShowMonitors={button => openTools('monitor', button)}
            onShowActivity={() => openTools('activity', document.activeElement instanceof HTMLElement ? document.activeElement : null)}
          />
        )}
        {/* Message timeline */}
        <InlineUiProvider host={inlineUiHost}>
          <MessageTimeline
            key={`${activeSessionId ?? 'new'}:${linkedHere?.jump ?? 0}`}
            linkedMessageId={linkedHere?.messageId}
            messages={messages}
            trackedAgents={trackedAgents}
            selfChanges={selfChanges}
            isLoading={isLoading}
            companionName={companionPersona?.name || 'Octipus'}
            companionAppearance={companionPersona?.appearance}
            ownCompanion
            connected={connectionStatus === 'connected'}
            waitingForInput={!!activeSessionId && [...permissions, ...approvals].some((request) => request.sessionId === activeSessionId)}
            listening={voiceActive && realtime.state === 'listening'}
            statusMessage={statusMessage}
            streamingText={isLoading && streaming?.sessionId === activeSessionId ? streaming.text : null}
            onOpenFile={setOpenFilePath}
            onResend={onResend}
            onRetry={onRetry}
            onBranch={previousCompanion || isCompanionChat || remoteWorkspace ? undefined : onBranch}
            onStopAndSend={onStopAndSend}
            sessionId={activeSessionId ?? undefined}
            transcriptPositions={positions === NO_TRANSCRIPT_POSITIONS ? undefined : positions}
            historyReady={!!activeSessionId && appliedMessageLoadsRef.current.has(activeSessionId)}
            older={older?.state}
            onLoadOlder={loadOlderMessages}
            separateActivity
            avatarMotionPaused
          />
        </InlineUiProvider>

        {/* Permission / approval banner — sits directly above the prompt
            input so the user doesn't have to hunt for it at the viewport
            bottom (which used to leave a big empty gap between chat
            content and the floating banner). The component is inline
            for /chat; other pages still use the floating version via
            app-shell. */}
        {activeSessionId && <div ref={reviewRequestRef} role="group" tabIndex={-1} aria-label="Requests for this conversation" className="order-2 shrink-0">
          {paneVisible && <GlobalPermissionBanner inline sessionId={activeSessionId} />}
        </div>}

        {paneVisible && workspaceId && activeSessionId && !remoteWorkspace && !impersonating &&
          !previousCompanion && Math.max(activeState?.protectionLevel ?? 0, activeRecord?.protectionLevel ?? 0) >= 3 &&
          (!activeChannelType || activeChannelType === 'webchat') &&
          <div className="order-2 max-h-[35dvh] shrink-0 overflow-auto">
            <FreshConversation workspaceId={workspaceId} sessionId={activeSessionId} companion={isCompanionChat}
              protectedChat busy={isLoading || !destinationReady || companionChat.isFetching}
              onStarted={(created, deleted) => {
                if (destinationRef.current.activeSessionId !== activeSessionId || !visibleCurrentPane()) return;
                ownSessionsRef.current.add(created.id);
                setSessions(prev => [created, ...prev.filter(s => !deleted || s.id !== activeSessionId)]);
                activateSession(created.id, true);
              }} />
          </div>}
        {/* Prompt input */}
        {previousCompanion ? <div className="order-3 shrink-0 p-3 text-center text-sm">
          This is a previous Companion chat.{' '}
          {companionSessionId && <button type="button" className="text-primary underline"
            onClick={() => activateSession(companionSessionId, true)}>Open current Companion</button>}
        </div> : <div className="session-composer order-3 shrink-0">
          {pickedElement && activeSessionId && !impersonating && <PickedElementCard element={pickedElement}
            onDismiss={() => setPickedElement(null)}
            onAdd={() => {
              composerRef.current?.appendText(elementText(pickedElement));
              const shot = elementShot(pickedElement);
              if (shot) composerRef.current?.attachFiles([shot]);
              setPickedElement(null);
            }} />}
          {activeSessionId && sideAnswers[activeSessionId] && <SideQuestionCard {...sideAnswers[activeSessionId]}
            onClose={() => setSideAnswers(previous => ({ ...previous, [activeSessionId]: undefined }))} />}
          {activeSessionId && !remoteWorkspace && (
            <ScheduleProposal key={activeSessionId} sessionId={activeSessionId} refreshKey={distillNudgeRefresh[activeSessionId] ?? 0} />
          )}
          {attachedFiles.length > 0 && <div className="mb-2 flex flex-wrap items-center gap-1.5">
            {attachedFiles.map(file => <span key={file.path} title={file.path}
              className="flex items-center gap-1 rounded-full border border-outline-variant/30 bg-surface-container-high px-2 py-0.5 text-xs text-on-surface-variant">
              <Paperclip className="h-3 w-3 shrink-0 text-primary" aria-hidden />
              <span className="max-w-48 truncate">{file.path.split(/[\\/]/).pop()}</span>
              <button type="button" onClick={() => setAttachedFiles(previous => previous.filter(item => item.path !== file.path))}
                aria-label="Remove attachment" className="rounded-full p-0.5 hover:bg-surface-container-highest">
                <X className="h-3 w-3" aria-hidden />
              </button>
            </span>)}
          </div>}
          {activeSessionId && (
            <QueuedMessages sessionId={activeSessionId} items={activeQueue} running={isLoading} cannotSteer={cannotSteer[activeSessionId] ?? {}} {...queueActions} />
          )}
          <PromptInput
            onSend={sendMessage}
            sessionId={activeSessionId}
            turnRunning={isLoading && !!activeSessionId && !showNewSessionDialog}
            followUp={followUp}
            onFollowUpChange={changeFollowUp}
            onSteerFirstQueued={activeQueue.some(item => item.status === 'pending' && !item.hasFiles && !item.content.trimStart().startsWith('/')) ? steerFirstQueued : undefined}
            onStop={remoteWorkspace ? undefined : stopTurn}
            hasAttachedFiles={attachedFiles.length > 0}
            composerRef={composerRef}
            /* A running turn can still receive guidance through the composer. */
            disabled={showNewSessionDialog}
            sendBlocked={restarting || !paneVisible || !destinationReady}
            keepPastesInline={isLoading}
            placeholder={showNewSessionDialog ? 'Choose a session type first...' : isCompanionChat ? 'Plan work, check progress, or park an idea...' : !activeSessionId ? 'Open a session from the launcher' : !destinationReady ? 'Type while the session loads…' : 'Send a message or change direction...'}
            voiceError={voiceStartError}
            voiceAvailable={voiceAvailable}
            realtimeMode={voiceActive}
            realtimeState={realtime.state}
            realtimePartial={realtime.partial}
            realtimeError={realtime.error}
            realtimeSpeaks={realtime.speaks}
            onInterruptRealtime={realtime.interrupt}
            // Voice is the `voice` module's (docs/MODULES.md): off, no toggle.
            onToggleRealtimeMode={voiceOn && destinationReady ? toggleRealtimeMode : undefined}
          />
        </div>}
      </div>

      {openFilePath && activeSessionId && (
        <div className="workspace-file-view flex min-h-0 min-w-0 flex-1 flex-col border-l border-outline-variant/10">
          <FileViewer
            key={`${activeSessionId}:${openFilePath}`}
            sessionId={activeSessionId}
            path={openFilePath}
            onClose={() => setOpenFilePath(null)}
            onAttach={attachFile}
            // The viewer covers the message box on a narrow screen.
            onReview={impersonating ? undefined : (text) => { setOpenFilePath(null); composerRef.current?.appendText(text); }}
            reloadSignal={(activeState?.fileChanges ?? []).filter(file => file.path.replace(/\\/g, '/') === openFilePath.replace(/\\/g, '/')).length}
          />
        </div>
      )}

      {paneVisible && tool && activeSessionId && <SessionTools key={activeSessionId} tool={tool}
        onChange={next => setToolSelection({ sessionId: activeSessionId, tool: next })} onClose={closeTools}>
        {tool === 'activity' && <ChatActivityDetails
          activity={activityBySession[activeSessionId]}
          statusMessage={statusMessage} updates={activityUpdates} agents={trackedAgents} onOpenFile={openFileFromTools} />}
        {tool === 'usage' && <SessionCost sessionId={activeSessionId} />}
        {tool === 'context' && <ContextPanel sessionId={activeSessionId} running={isLoading} onCompact={() => { void sendMessage('/compact'); }} />}
        {tool === 'models' && <div className="space-y-4">
          <SessionModelControlsPanel sessionId={activeSessionId} />
          <Link href="/models" className="text-sm text-primary underline">Model defaults and providers</Link>
        </div>}
        {tool === 'environment' && <EnvironmentSelector sessionId={activeSessionId} running={isLoading} />}
        {tool === 'output' && <fieldset className="space-y-2">
          <legend className="mb-2 text-sm text-on-surface-variant">Response format</legend>
          {([
            ['auto', 'Let the assistant choose'],
            ['chat', 'Reply in chat'],
            ['file', 'Create an editable file'],
          ] as const).map(([mode, label]) => <label key={mode}
            className="flex cursor-pointer items-center gap-3 rounded-xl border border-outline-variant/60 px-4 py-3 text-sm hover:bg-surface-container-high has-checked:border-primary/40 has-checked:bg-primary/5">
            <input type="radio" name="response-format" checked={outputMode === mode} onChange={() => setOutputMode(mode)} />
            {label}
          </label>)}
        </fieldset>}
        {tool === 'files' && <SessionFiles sessionId={activeSessionId} onOpenFile={openFileFromTools} />}
        {tool === 'changes' && <ChangesTab sessionId={activeSessionId}
          onReview={impersonating ? undefined : (text) => { closeTools(); composerRef.current?.appendText(text); }} />}
        {tool === 'plan' && <WorkPlanPanel sessionId={activeSessionId} running={isLoading} onPlanMode={enabled => { void sendMessage(enabled ? '/plan on' : '/plan off'); }} />}
        {tool === 'skills' && <SkillUsage sessionId={activeSessionId} running={isLoading} />}
        {tool === 'monitor' && <MonitorPanel sessionId={activeSessionId} />}
        {tool === 'guests' && <GuestLinksPanel sessionId={activeSessionId} onSent={closeTools}
          onEdit={text => { closeTools(); composerRef.current?.appendText(text); }} />}
        {tool === 'handover' && <HandOver key={activeSessionId} sessionId={activeSessionId} messages={messages} hasOlder={!!older} workspaceKind={activeWorkspace?.kind}
          running={isLoading} onSend={text => { closeTools(); void sendMessage(text); }} />}
        {tool === 'learning' && <>
          <DistillNudge key={activeSessionId} sessionId={activeSessionId} refreshKey={distillNudgeRefresh[activeSessionId] ?? 0} hidden={isLoading} />
          <LearningPanel sessionId={activeSessionId} />
        </>}
      </SessionTools>}
    </div>
  );
}
