'use client';

import { EnvironmentSelector } from '@/components/chat/environment-selector';
import { reconcileChatMessages } from '../../../src/shared/chat-reconciliation';
import { CHAT_INBOX_RESOURCE, CHAT_MESSAGE_MAX_CHARS, EXTERNAL_CHANNEL_TYPES } from '../../../src/shared/chat-gateway';
import { SessionCost } from '@/components/chat/session-cost';
import { SkillUsage } from '@/components/skills/skill-usage';

import { PanelRight, PanelRightClose, Paperclip, Sparkles, X } from 'lucide-react';
import { useCallback, useEffect, useMemo, useRef, useState } from 'react';
import { useQuery } from '@tanstack/react-query';
import Link from 'next/link';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { useRouter, useSearchParams } from 'next/navigation';
import type { ResolvedPersona } from '../../../src/shared/persona-types';
import { usePermissions } from '@/lib/permission-context';
import FileViewer from '@/components/chat/file-viewer';
import MessageTimeline, {
  type ChatMessageData,
  type MessageMetadata,
  type TeamState,
  type TrackedAgent,
} from '@/components/chat/message-timeline';
import { NewSessionDialog, type NewSessionOptions } from '@/components/chat/new-session-dialog';
import PromptInput, { type Attachment, type PromptInputHandle } from '@/components/chat/prompt-input';
import { type InlineUiBlockData, type InlineUiHost, InlineUiProvider, type InlineUiSendAction, refreshInlineUiBlock } from '@/components/chat/inline-ui/context';
import { inlineUiMarkerIds } from '../../../src/shared/inline-ui/fence';
import type { InlineUiReport } from '../../../src/shared/inline-ui/bridge';
import type { InlineUiViewAction } from '../../../src/shared/inline-ui/view';
import { type SessionInfo, type SessionListStatus, SessionList } from '@/components/chat/session-list';
import SidePanel from '@/components/chat/side-panel';
import MonitorPanel from '@/components/chat/monitor-panel';
import LearningPanel from '@/components/chat/learning-panel';
import DistillNudge from '@/components/chat/distill-nudge';
import WorkPlanPanel from '@/components/chat/work-plan-panel';
import ContextPanel from '@/components/chat/context-panel';
import { ChatActivityStrip, type SessionActivity } from '@/components/chat/activity-strip';
import { deliveryActivity, responseActivity, updateActivity } from '@/components/chat/activity-state';
import { CLI_QUESTION_TOOL } from '../../../src/shared/cli-questions';
import { GlobalPermissionBanner } from '@/components/global-permission-banner';
import type { SwarmTreeEvent } from '@/components/swarm-tree';
import { useVoiceRealtime } from '@/hooks/useVoiceRealtime';
import type { VoiceStatus } from '@/lib/types/voice';
import { fetchPersistedAgentEvents } from '@/hooks/useAgentEvents';
import { api, ApiError, getApiUrl } from '@/lib/api';
import { mediaFromAttachments, mediaFromResult } from '@/lib/turn-media';
import { useModuleOn, usePageOn } from '@/lib/modules';
import type { ClientMessage, GatewayEvent, GatewayMessage } from '@/lib/gateway';
import { useGateway, useGatewayMessages, useGatewayStatus } from '@/lib/gateway-context';
import { useWorkspace } from '@/lib/workspace-context';
import type { ToolInputPreview, ToolResultPreview } from '../../../src/shared/work-stream';
import SessionModelControlsPanel from '@/components/chat/session-model-controls';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { useSessionValue } from '@/components/chat/use-session-value';
import type { TranscriptPosition } from '@/components/chat/message-timeline';
import type { AgentCompletionReason } from '../../../src/shared/agent-completion';
import { workspaceDeskSchema, workspaceRunsSchema } from '../../../src/shared/workspace-desk';

/**
 * `error` frame codes that refuse a `chat.send` before any turn starts: too
 * long or malformed, rate-limited, or a session that is gone. No `chat.error`
 * follows them.
 */
const REFUSED_SEND_CODES: ReadonlySet<string> = new Set(['INVALID_MESSAGE', 'RATE_LIMITED', 'SESSION_NOT_FOUND']);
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
  messages: ChatMessageData[];
  trackedAgents: Map<string, TrackedAgent>;
  teams: Map<string, TeamState>;
  totalTokens: number;
  /** Cumulative wall-clock across all completed swarm nodes (ms). */
  swarmDurationMs: number;
  fileChanges: FileChange[];
}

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

function newSessionState(): SessionState {
  return {
    messages: [welcomeMessage()],
    trackedAgents: new Map(),
    teams: new Map(),
    totalTokens: 0,
    swarmDurationMs: 0,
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


const NO_FILE_REFS: Array<{ path: string; version: string }> = [];
const NO_TRANSCRIPT_POSITIONS = new Map<string, TranscriptPosition>();

export default function ChatPage() {
  const { activeWorkspace } = useWorkspace();
  const router = useRouter();
  const companionChat = useCompanionChat();
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const [showComposerModels, setShowComposerModels] = useState(false);
  const reviewRequestRef = useRef<HTMLDivElement>(null);
  const reviewActiveRequest = useCallback(() => reviewRequestRef.current?.focus(), []);
  const [activityBySession, setActivityBySession] = useState<Record<string, SessionActivity>>({});
  const changeActivity = (id: string, change: (previous?: SessionActivity) => SessionActivity | undefined) => {
    if (!desktop) return;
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
  const historyPauseUntilRef = useRef(new Map<string, number>());
  const deletedSessionsRef = useRef<Set<string>>(new Set());
  const [activeSessionId, setActiveSessionId] = useState<string | null>(null);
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
  // Observe the dock's workspace-scoped live snapshot so the sidebar does not
  // create a separate poll or infer runtime state from the active session flag.
  const workspaceId = activeWorkspace?.id;
  const liveWork = useQuery({
    queryKey: ['workspace-live-work', workspaceId],
    enabled: desktop && !!workspaceId && activeWorkspace?.kind !== 'remote',
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return workspaceRunsSchema.parse(await api.get('/sessions/desk?view=live', { retryRateLimit: false }));
    },
    staleTime: 5_000,
    retry: false,
  });
  const savedWork = useQuery({
    queryKey: ['workspace-desk', workspaceId],
    enabled: desktop && !!workspaceId && activeWorkspace?.kind === 'personal',
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return workspaceDeskSchema.parse(await api.get('/sessions/desk', { retryRateLimit: false }));
    },
    staleTime: 90_000,
    refetchInterval: 30_000,
    retry: false,
  });
  const sessionStatuses = useMemo(() => {
    const status = new Map<string, SessionListStatus>();
    if (!desktop || !workspaceId || knownSessionScope?.workspaceId !== workspaceId) return status;
    const runs = new Map((liveWork.data?.sessions ?? []).map(run => [run.id, run]));
    const saved = new Map((savedWork.data?.sessions ?? []).map(session => [session.id, session.state]));
    const requests = new Set(activityRequests.map(request => request.sessionId));
    for (const { id, status: stored } of sessions) {
      if (!knownSessionScope.ids.has(id)) continue;
      const run = runs.get(id);
      const activity = connectionStatus === 'connected' ? activityBySession[id] : undefined;
      const state = saved.get(id);
      if (requests.has(id) || run?.needsInput) status.set(id, 'needsYou');
      else if (activity?.waits && Object.keys(activity.waits).length) status.set(id, 'blocked');
      else if (activity?.status === 'queued' || run?.queued) status.set(id, 'queued');
      else if (run?.running || run?.pipeline?.status === 'running' || activity?.status === 'working') status.set(id, 'working');
      else if (run?.pipeline?.status === 'paused' || stored === 'paused' || state === 'paused') status.set(id, 'paused');
      else if (activity?.status === 'failed' || stored === 'failed') status.set(id, 'failed');
      else if (state === 'blocked') status.set(id, 'blocked');
    }
    return status;
  }, [desktop, workspaceId, knownSessionScope, liveWork.data, savedWork.data, activityRequests, sessions, connectionStatus, activityBySession]);
  const selectionVersion = useRef(0);
  const clearActiveSelection = useCallback(() => {
    selectionVersion.current++;
    setActiveSessionId(null);
    localStorage.removeItem(STORAGE_KEY_ACTIVE);
    const params = new URLSearchParams(window.location.search);
    params.delete('session');
    router.replace(`/chat${params.size ? `?${params.toString()}` : ''}`);
  }, [router]);
  /** The open session, for callbacks registered once (the reconnect reload). */
  const activeSessionIdRef = useRef<string | null>(null);
  useEffect(() => { activeSessionIdRef.current = activeSessionId; }, [activeSessionId]);
  const [sessionStates, setSessionStates] = useState<Map<string, SessionState>>(new Map());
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
  /** Root reply text streamed so far for one session/iteration; superseded by chat_response. */
  const [streaming, setStreaming] = useState<{ sessionId: string; iteration: number; text: string } | null>(null);
  const [showSidePanel, setShowSidePanel] = useState(true);
  const [showCompactSessions, setShowCompactSessions] = useState(false);
  const compactSessionButtonRef = useRef<HTMLButtonElement>(null);
  const compactSessionDrawerRef = useRef<HTMLDivElement>(null);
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
  const [outputMode, setOutputMode] = useState<'auto' | 'chat' | 'file'>('auto');
  // When the file panel opens, auto-collapse the right sidebar to make room
  // (FHD assumption) and restore its previous state on close. The user can
  // still toggle the sidebar manually while a file is open.
  const fileOpenRef = useRef<string | null>(null);
  const sidebarRestoreRef = useRef(true);
  useEffect(() => {
    const wasOpen = fileOpenRef.current;
    if (!wasOpen && openFilePath) {
      sidebarRestoreRef.current = showSidePanel;
      setShowSidePanel(false);
    } else if (wasOpen && !openFilePath) {
      setShowSidePanel(sidebarRestoreRef.current);
    }
    fileOpenRef.current = openFilePath;
    // eslint-disable-next-line react-hooks/exhaustive-deps -- run on file open/close only; capture the sidebar state at open time
  }, [openFilePath]);
  const [showNewSessionDialog, setShowNewSessionDialog] = useState(false);
  const [pendingDraft, setPendingDraft] = useSessionValue<string | null>('pending-draft', null, null);
  const clearPendingDraft = useCallback((id: string) => {
    setPendingDraft(current => current === id ? null : current);
  }, [setPendingDraft]);
  const creatingSession = useRef(false);
  const [maxTokenBudget, setMaxTokenBudget] = useState(0);
  const [retentionDays, setRetentionDays] = useState<number | undefined>(undefined);
  // Append-only queue of swarm events from the WS stream. We used to hold the
  // single "latest" event in state, but React 18 batches multiple state
  // updates inside an onmessage burst — when two swarm events arrived in the
  // same render, only the most recent one survived, so the first spawn went
  // unrendered. The SwarmTree consumer tracks its own processed index, so a
  // queue never loses events even under batching.
  const [swarmEvents, setSwarmEvents] = useState<SwarmTreeEvent[]>([]);
  /** isLoading before the last send: a steered message joins a run, it doesn't start one. */
  const loadingBeforeSendRef = useRef(false);
  /**
   * The session of this tab's last `chat.send` until its `chat.delivery`
   * shows the server took it. A send refused before its turn starts gets an
   * `error` frame only (no `chat.error`); this is where it is reported.
   */
  const pendingSendRef = useRef<{ sid: string; turnId?: string } | null>(null);
  /** A view's answer in that send: told when the server refuses it, so the block says why and opens again. */
  const pendingActionRef = useRef<{ sid: string; refused: (message: string) => void } | null>(null);
  /** Sessions this tab created: the only ones an event may open while no session is. */
  const ownSessionsRef = useRef<Set<string>>(new Set());
  // Durable cursors avoid reloading every event for every agent on the 10s
  // session poll. Parsed history stays here so each new DB page is applied once.
  const agentHistoryCacheRef = useRef<Map<string, AgentHistoryCache>>(new Map());

  // Active session state
  const activeState = activeSessionId ? sessionStates.get(activeSessionId) : null;
  const destinationReady = !activeSessionId || sessions.some(session => session.id === activeSessionId) || appliedMessageLoadsRef.current.has(activeSessionId);
  const messages = activeState?.messages || [welcomeMessage()];
  const trackedAgents = activeState?.trackedAgents || new Map();
  const teams = activeState?.teams || new Map();
  const sessionTotalTokens = activeState?.totalTokens || 0;
  const swarmDurationMs = activeState?.swarmDurationMs || 0;

  // Update a session's state
  const updateSessionState = useCallback((sessionId: string, updater: (prev: SessionState) => SessionState) => {
    setSessionStates(prev => {
      const next = new Map(prev);
      const current = next.get(sessionId) || newSessionState();
      next.set(sessionId, updater(current));
      return next;
    });
  }, []);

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
    const workspaceId = api.getWorkspaceId();
    try {
      const data = await api.get<{ sessions: Array<{ id: string; title: string; updatedAt: string; messageCount: number; tokenCount?: number; status: string; channelType?: string; pinned?: boolean; context?: { devMode?: boolean; projectName?: string } }>; maxTokenBudget?: number; retentionDays?: number }>('/sessions');
      if (api.getWorkspaceId() !== workspaceId) return [];
      setSessionListError(null);
      if (Array.isArray(data?.sessions)) setKnownSessionScope({ workspaceId, ids: new Set(data.sessions.map(session => session.id)) });
      if (data?.sessions?.length === 0) setSessions([]);
      if (data?.maxTokenBudget != null) setMaxTokenBudget(data.maxTokenBudget);
      if (data?.retentionDays != null) setRetentionDays(data.retentionDays);
      if (data?.sessions?.length) {
        const items: SessionInfo[] = data.sessions
          .filter(s => s.status === 'active' || (desktop && (s.status === 'paused' || s.status === 'failed')))
          .filter(s => !deletedSessionsRef.current.has(s.id))
          .slice(0, 50)
          .map(s => ({
            id: s.id,
            title: s.title || 'Untitled',
            updatedAt: s.updatedAt,
            messageCount: s.messageCount,
            tokenCount: s.tokenCount || 0,
            status: s.status,
            devMode: s.context?.devMode,
            projectName: s.context?.projectName,
            channelType: s.channelType,
            pinned: s.pinned,
          }));
        setSessions(items);
        setPendingDraft(current => items.some(item => item.id === current && item.messageCount > 0) ? null : current);

        // Sync token counts into session states
        for (const s of items) {
          if (s.tokenCount > 0) {
            updateSessionState(s.id, (prev) => ({
              ...prev,
              totalTokens: Math.max(prev.totalTokens, s.tokenCount),
            }));
          }
        }

        return items.filter(item => item.status === 'active');
      }
    } catch (error) {
      // History shows the shared rate-limit pause; avoid a second overlay.
      if (!(error instanceof ApiError && error.status === 429)) {
        setSessionListError('Session list could not refresh. It will retry automatically.');
      }
    }
    return [];
  }, [desktop, updateSessionState, setPendingDraft]);

  // Load messages for a session
  const loadSessionMessages = useCallback(async (sessionId: string) => {
    const workspaceId = api.getWorkspaceId();
    if (historyInFlightRef.current.has(sessionId) || Date.now() < (historyPauseUntilRef.current.get(sessionId) ?? 0)) return;
    historyInFlightRef.current.add(sessionId);
    const revision = (messageLoadsRef.current.get(sessionId) ?? 0) + 1;
    messageLoadsRef.current.set(sessionId, revision);
    try {
      const data = await api.get<{ messages: Array<{ id: string; role: string; content: string; createdAt: string; metadata?: { kind?: string; limit?: MessageMetadata['limit']; inlineUiProvenance?: { id: string }; inlineUiAction?: Pick<InlineUiViewAction, 'blockId' | 'name' | 'context'>; attachments?: unknown } | null }> }>(
        `/sessions/${sessionId}/messages?roles=user,assistant,system&limit=10000`, { retryRateLimit: false }
      ).catch((error: unknown) => {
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
        ? data.messages.map((m) => ({
            id: m.id,
            role: m.role as ChatMessageData['role'],
            content: m.content,
            timestamp: new Date(m.createdAt),
            ...(m.metadata?.kind === 'progress' && { activityOnly: true }),
            // A turn refused by a spend budget keeps its card after a reload.
            ...(m.metadata?.limit && { metadata: { limit: m.metadata.limit } }),
            // Sent from an interactive answer's suggestion: its chip.
            ...((m.metadata?.inlineUiProvenance || m.metadata?.inlineUiAction) && { fromInlineUi: true }),
            // An answer from a view's button: its values under the bubble.
            ...(m.metadata?.inlineUiAction && { inlineUiAction: m.metadata.inlineUiAction }),
            // The answer's images and speech (generate_image, speak).
            ...withMedia(mediaFromAttachments(m.metadata?.attachments)),
          }))
        : [welcomeMessage()];

      updateSessionState(sessionId, prev => {
        if (revision < (appliedMessageLoadsRef.current.get(sessionId) ?? 0)) return prev;
        appliedMessageLoadsRef.current.set(sessionId, revision);
        return { ...prev, messages: reconcileChatMessages(msgs, prev.messages) };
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
      if (error instanceof ApiError && error.status === 429) {
        historyPauseUntilRef.current.set(sessionId, Date.now() + error.retryAfterMs);
        setHistoryErrors(prev => ({ ...prev, [sessionId]: 'Chat sync is taking a short pause because the server limited automatic refreshes. Your agent continues working. Sync resumes automatically.' }));
      } else {
        setHistoryErrors(prev => ({ ...prev, [sessionId]: 'Chat sync is temporarily unavailable. Your displayed messages are kept; Octipus will retry automatically.' }));
      }
    } finally { historyInFlightRef.current.delete(sessionId); }
  }, [updateSessionState, clearPendingDraft]);

  // Initialize
  useEffect(() => {
    if (!mounted) {
      setMounted(true);
      // `?session=<id>` opens that chat (a room's "Ask privately"), else the last one.
      const requestedSession = new URLSearchParams(window.location.search).get('session');
      const savedActive = localStorage.getItem(STORAGE_KEY_ACTIVE);

      const version = selectionVersion.current;
      loadSessions().then((items) => {
        if (selectionVersion.current !== version) return;
        // Explicit links also work when the controller is outside the recent
        // sessions page. The messages endpoint still enforces ownership.
        const target = requestedSession ?? (savedActive && items.some(t => t.id === savedActive) ? savedActive : items[0]?.id);
        if (target) {
          setActiveSessionId(target);
          loadSessionMessages(target);
        }
      });

    }
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mounted]);

  // Persist active session
  useEffect(() => {
    if (activeSessionId) {
      localStorage.setItem(STORAGE_KEY_ACTIVE, activeSessionId);
      const params = new URLSearchParams(window.location.search);
      if (params.get('session') !== activeSessionId) {
        params.set('session', activeSessionId);
        router.replace(`/chat?${params.toString()}`);
      }
    }
  }, [activeSessionId, router]);

  // Refresh sessions when the active workspace changes.
  // Sessions are workspace-scoped via the X-Octipus-Workspace header; without
  // re-loading here the user has to navigate away and back to see the list
  // for the newly selected workspace.
  const resolvedChatWorkspace = useRef<string | null>(null);
  useEffect(() => {
    if (!mounted || !activeWorkspace?.id) return;
    const previousWorkspace = resolvedChatWorkspace.current;
    resolvedChatWorkspace.current = activeWorkspace.id;
    const changedWorkspace = previousWorkspace !== null && previousWorkspace !== activeWorkspace.id;
    const version = selectionVersion.current;
    loadSessions().then((items) => {
      if (api.getWorkspaceId() !== activeWorkspace.id || selectionVersion.current !== version) return;
      // Initial scope resolution is not a switch: a valid explicit link can
      // be outside the recent list. Only a real workspace change discards it.
      if (changedWorkspace && activeSessionId && !items.some(session => session.id === activeSessionId)) {
        if (items[0]?.id) {
          setActiveSessionId(items[0].id);
          loadSessionMessages(items[0].id);
        } else clearActiveSelection();
        return;
      }
      // A late workspace response can supersede an unscoped startup fetch.
      // Select from the scoped list if no explicit or local selection won.
      if (!activeSessionId && !new URLSearchParams(window.location.search).has('session')) {
        const saved = localStorage.getItem(STORAGE_KEY_ACTIVE);
        const target = items.find(session => session.id === saved)?.id ?? items[0]?.id;
        if (target) {
          setActiveSessionId(target);
          loadSessionMessages(target);
        }
      }
    });
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeWorkspace?.id, mounted]);

  // Poll the open session's history only when the gateway can't deliver it:
  // the connection is down, or the session belongs to an external channel
  // (Telegram, Slack…) whose turns run outside any gateway connection. A
  // live web session gets its messages as events, and a reconnect reloads;
  // it polls only until its agents' earlier history is paged in.
  const activeChannelType = sessions.find((s) => s.id === activeSessionId)?.channelType;
  const pollHistory = gatewayStatus !== 'connected' || EXTERNAL_CHANNELS.has(activeChannelType ?? '')
    || (!!activeSessionId && historyBackfill.has(activeSessionId));
  useEffect(() => {
    if (!activeSessionId || !pollHistory) return;
    const interval = setInterval(() => {
      if (document.visibilityState === 'hidden') return;
      void loadSessionMessages(activeSessionId);
      void loadSessions();
    }, 10_000); // Every 10 seconds
    return () => clearInterval(interval);
  }, [activeSessionId, pollHistory, loadSessionMessages, loadSessions]);

  // The list still changes without this tab (a channel opens a session, a
  // title is set): refresh it on its own, less often, while history is live.
  useEffect(() => {
    if (pollHistory) return;
    const interval = setInterval(() => {
      if (document.visibilityState === 'hidden') return;
      void loadSessions();
    }, 60_000);
    return () => clearInterval(interval);
  }, [pollHistory, loadSessions]);

  // On every (re)connect: the session list and the open session may have
  // moved while this tab was offline.
  useEffect(() => gateway.onStatus((status) => {
    if (status !== 'connected') return;
    void loadSessions();
    if (activeSessionIdRef.current) void loadSessionMessages(activeSessionIdRef.current);
  }), [gateway, loadSessions, loadSessionMessages]);

  // The open session's missed events are replayed after a reconnect.
  useEffect(() => (activeSessionId ? gateway.watchSession(activeSessionId) : undefined), [gateway, activeSessionId]);

  useGatewayMessages((message: GatewayMessage) => {
    if (message.type === 'event') {
      handleGatewayEvent(message.event);
    } else if (message.type === 'replay' && message.gap) {
      // More was missed than the server kept (or this tab saw nothing of the
      // session live): reload the transcript.
      void loadSessionMessages(message.sessionId);
    } else if (message.type === 'chat.delivery') {
      changeActivity(message.sessionId, previous => deliveryActivity(previous, message));
      clearPendingDraft(message.sessionId);
      // The server took this tab's send (steered, queued, started): a later
      // error frame is not its refusal. Other events of the session are not
      // this answer — a running turn's stream can arrive before the refusal.
      const pending = pendingSendRef.current;
      if (message.sessionId === pending?.sid && (!desktop || message.turnId === pending.turnId)) pendingSendRef.current = null;
      if (message.sessionId === pendingActionRef.current?.sid) pendingActionRef.current = null;
    } else if (message.type === 'error') {
      handleSendRefused(message);
    }
  });

  // While this page is open the connection says so (`chat:inbox`): an in-app
  // delivery counts as delivered only when a chat page can show it.
  useEffect(() => {
    if (gatewayStatus !== 'connected') return;
    gateway.send({ type: 'subscribe', resources: [CHAT_INBOX_RESOURCE] });
    return () => { gateway.send({ type: 'unsubscribe', resources: [CHAT_INBOX_RESOURCE] }); };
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
    if (!pending) return;
    const { sid, turnId } = pending;
    // A native preview send has an explicit correlation ID. Classic sends
    // retain the older code filter because their errors may lack a turn ID.
    if (desktop ? !turnId || message.sessionId !== sid || message.turnId !== turnId : !REFUSED_SEND_CODES.has(message.code)) return;
    const text = message.message;
    pendingSendRef.current = null;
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

  /**
   * The reply of a finished turn (`chat.response`), from any tab of this
   * user. `event` is the gateway event: its id names the bubble, so a replay
   * of the same event, or the persisted copy REST brings back, is not shown
   * twice.
   */
  const handleChatResponse = (data: { response?: string; sessionId?: string; agentId?: string; classification?: { type?: string }; metadata?: Record<string, any>; content?: unknown; media?: unknown }, event?: { id: string; timestamp: number }) => {
    // Interactive answers in a reply that arrives now may start at once (D10).
    if (typeof data.response === 'string') for (const id of inlineUiMarkerIds(data.response)) liveInlineUiRef.current.add(id);
    if (concernsThisTab(data.sessionId)) {
      setIsLoading(false);
      setStatusMessage(null);
    }
    const streamSid = data.sessionId || activeSessionId;
    setStreaming((prev) => (prev && prev.sessionId !== streamSid ? prev : null));
    const meta: MessageMetadata | undefined = data.metadata ? {
      model: data.metadata.model,
      tokens: data.metadata.tokens,
      latencyMs: data.metadata.latencyMs,
      cached: data.metadata.cached,
      limit: data.metadata.limit,
    } : undefined;

    const sid = data.sessionId || activeSessionId;
    // `/clear` returns the literal "[clear]" sentinel for webchat clients.
    // Wipe the visible message list and tracked agents/teams instead of
    // appending "[clear]" as an assistant message. The root agent side
    // has already recorded clearedAt on the session so future replies
    // ignore pre-clear history.
    if (sid && typeof data.response === 'string' && data.response.trim() === '[clear]') {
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
        teams: new Map(),
        totalTokens: 0,
        swarmDurationMs: 0,
        fileChanges: [],
      }));
      return;
    }
    if (sid) {
      updateSessionState(sid, (prev) => {
        // Finalize any agents still marked as 'running'.
        // If the response indicates the task was stopped/aborted, mark as 'stopped'.
        const responseText = typeof data.content === 'string' ? data.content : '';
        const wasStopped = responseText.includes('stopped') || responseText.includes('aborted');
        const finalStatus = wasStopped ? 'stopped' : 'completed';
        const now = Date.now();
        const next = new Map(prev.trackedAgents);
        Array.from(next.entries()).forEach(([id, agent]) => {
          if (agent.status === 'running') {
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
        // Already shown: the same event (a replay), or its persisted row from
        // the reload a reconnect does — a stored reply to the latest question,
        // with this text, from about this time.
        const shown = prev.messages.some((m) => {
          if (event && m.id === `gw-${event.id}`) return true;
          if (m.role !== 'assistant' || m.content !== content || /^(\d+|gw-.+)$/.test(m.id)) return false;
          const at = new Date(m.timestamp).getTime();
          return at >= askedAt && Math.abs(at - repliedAt) < 60_000;
        });
        return {
          ...prev,
          trackedAgents: next,
          messages: shown ? prev.messages : [...prev.messages, {
            id: event ? `gw-${event.id}` : Date.now().toString(),
            role: 'assistant',
            content,
            // Never before the message that asked (server and client clocks differ).
            timestamp: new Date(Math.max(repliedAt, askedAt + 1)),
            agentId: data.agentId,
            classification: data.classification?.type,
            metadata: meta,
            ...withMedia(mediaFromResult(data.media)),
            arrivedLiveAt: now,
          }],
          totalTokens: data.metadata?.sessionTotalTokens != null
            ? data.metadata.sessionTotalTokens
            : prev.totalTokens + (meta?.tokens || 0),
        };
      });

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
    // Persona narration: render as inline chat bubble so the root agent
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

    // Swarm lifecycle events — funnel into the SwarmTree component AND
    // into the per-session trackedAgents map so the sidepanel's agent
    // count / duration / iteration / token columns populate live.
    // Previously only `worker_spawned` (root agent → pipeline worker
    // path) touched trackedAgents, so swarm-spawned children were
    // invisible to the sidepanel until a page reload re-hydrated the
    // agent log from REST.
    if (
      typeof data.event === 'string' &&
      (data.event === 'swarm.node_spawned' || data.event === 'swarm.node_completed')
    ) {
      // First spawn often arrives BEFORE chat_response, when activeSessionId
      // is still null. SwarmTree keys off activeSessionId — without
      // adopting the event's session id now, the live tree stays empty
      // until the user reloads the page. Adopt it eagerly here — only a
      // session this tab created, never another tab's.
      if (eventSessionId) adoptOwnSession(eventSessionId);
      setSwarmEvents((prev) => {
        const next = prev.concat({
          type: data.event,
          payload: data.payload,
        } as SwarmTreeEvent);
        // Cap so a long-running session doesn't grow the array forever.
        // SwarmTree tracks its consumed index relative to length, so we
        // only trim when well past anything still relevant.
        return next.length > 1000 ? next.slice(-500) : next;
      });

      const p = data.payload as {
        nodeId: string;
        parentNodeId?: string | null;
        kind?: 'root' | 'agent' | 'subagent';
        role?: string;
        model?: string;
        status?: string;
        usedTokens?: number;
        durationMs?: number;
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
        // Session-level aggregates — drive Session Stats badges.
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
              iterations: existing?.iterations,
              parentAgentId: p.parentNodeId ?? existing?.parentAgentId,
            });
          }
          // Swarm duration represents wall-clock time of each swarm
          // (the root agent's runtime). Sub-agent durations should NOT
          // be added — those are nested inside the root agent's time.
          // Total across multiple swarms in a session = sum of each
          // root agent's duration.
          const swarmDurationDelta = p.kind === 'root' ? duration : 0;
          return {
            ...prev,
            trackedAgents: nextAgents,
            totalTokens: (prev.totalTokens || 0) + tokens,
            swarmDurationMs: (prev.swarmDurationMs || 0) + swarmDurationDelta,
          };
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
    const eventSessionId = event.sessionId;
    if (eventSessionId) changeActivity(eventSessionId, previous => updateActivity(previous, event));
    const sid = eventSessionId || activeSessionId;
    const payload = (event.payload ?? {}) as Record<string, any>;

    switch (event.type) {
      case 'chat.response': {
        const result = (payload.response ?? {}) as Record<string, any>;
        handleChatResponse({ ...result, sessionId: eventSessionId ?? result.sessionId }, { id: event.id, timestamp: event.timestamp });
        refreshDistillNudge(eventSessionId ?? result.sessionId);
        // The turn set the session's title and counts; the list isn't polled
        // as often while the gateway is live.
        void loadSessions();
        break;
      }

      // A finished turn's answer now carries the offer to distil it (published after the answer).
      case 'session.skill_nudge':
        refreshDistillNudge(eventSessionId);
        break;

      case 'chat.error':
        if (concernsThisTab(eventSessionId)) {
          setIsLoading(false);
          setStatusMessage(null);
        }
        setStreaming((prev) => (prev && prev.sessionId !== sid ? prev : null));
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

      case 'chat.message': {
        if (payload.injected === true) {
          // A message steered into the running turn. This tab sent it: it is
          // already on screen and joined a run — it doesn't start one.
          if (event.source === `steer:${gateway.getConnectionId()}`) {
            if (concernsThisTab(eventSessionId)) setIsLoading(loadingBeforeSendRef.current);
            break;
          }
        }
        // Another tab's steer, a side question's answer, or an in-app
        // delivery (`webchat:<you>`): show it in its session.
        const target = sid;
        if (!target || typeof payload.content !== 'string') break;
        // Another tab answered a view: the block shows that answer, fetched again.
        if (typeof payload.inlineUiAction?.blockId === 'string') refreshInlineUiBlock(target, payload.inlineUiAction.blockId);
        updateSessionState(target, (prev) => ({
          ...prev,
          messages: prev.messages.some((m) => m.id === `gw-${event.id}`) ? prev.messages : [...prev.messages, {
            id: `gw-${event.id}`,
            role: payload.role === 'user' ? 'user' : 'assistant',
            content: payload.content,
            timestamp: new Date(event.timestamp),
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
      case 'agent.spawned':
        handleTurnEvent({ event: 'worker_spawned', data: payload }, sid);
        break;
      case 'agent.completed':
        handleTurnEvent({ event: 'worker_completed', data: payload }, sid);
        break;
      case 'pipeline.event':
        handleTurnEvent({ event: 'pipeline_event', data: payload }, sid);
        break;
      case 'team.started':
        handleTurnEvent({ event: 'team_started', data: payload }, sid);
        break;
      case 'team.completed':
        handleTurnEvent({ event: 'team_completed', data: payload }, sid);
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
              id: update.messageId, role: 'assistant', content: update.message, activityOnly: true,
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
            if (sessionId) loadSessionMessages(sessionId);
            break;
          }
          case 'stage_completed': {
            const note = pe.note ? ` (${pe.note})` : '';
            setTurnStatus(`Stage "${pe.name}" completed${note}`);
            // Stage messages are persisted to DB by the backend — reload to pick them up
            if (sessionId) loadSessionMessages(sessionId);
            break;
          }
          case 'plan_item_started':
            setTurnStatus(`Plan loop: next item "${pe.title}"${pe.remaining ? ` (${pe.remaining} more after this)` : ''}`);
            break;
          case 'plan_limit_reached':
            setTurnStatus(`Plan loop limit reached (${pe.maxItems}) — ${pe.skipped} item${pe.skipped === 1 ? '' : 's'} skipped`);
            if (sessionId) loadSessionMessages(sessionId);
            break;
          case 'auto_approved':
            setTurnStatus(`Approved automatically at "${pe.name}" (no one was watching)`);
            if (sessionId) loadSessionMessages(sessionId);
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
            totalTokens: d.totalTokens ? prev.totalTokens + d.totalTokens : prev.totalTokens,
          };
        });
        break;
      }

      case 'team_started': {
        const d = data.data as any;
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.teams);
          next.set(d.teamId, { id: d.teamId, memberIds: [], status: 'running' });
          return { ...prev, teams: next };
        });
        break;
      }

      case 'team_completed': {
        const d = data.data as any;
        updateSessionState(sessionId, (prev) => {
          const next = new Map(prev.teams);
          const existing = next.get(d.teamId);
          if (existing) {
            next.set(d.teamId, { ...existing, status: 'completed', durationMs: d.durationMs });
          }
          return { ...prev, teams: next };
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
  const createSession = () => {
    if (creatingSession.current) return;
    if (desktop && pendingDraft) router.push(`/chat?session=${encodeURIComponent(pendingDraft)}`);
    else setShowNewSessionDialog(true);
  };

  const handleCreateSession = async (opts: NewSessionOptions) => {
    if (creatingSession.current) return;
    creatingSession.current = true;
    try {
      const title = opts.devMode ? `Dev: ${opts.projectName || 'project'}` : 'New Chat';
      const context = opts.devMode
        ? { devMode: true, projectPath: opts.projectPath, projectName: opts.projectName }
        : {};

      const result = await api.post<{ id: string; title: string; updatedAt: string; messageCount: number; status: string }>('/sessions', {
        channelType: 'webchat',
        channelId: `chat-${Date.now().toString(36)}`,
        title,
        context,
      });
      if (result?.id) {
        const item: SessionInfo = {
          id: result.id,
          title: result.title || title,
          updatedAt: result.updatedAt || new Date().toISOString(),
          messageCount: 0,
          tokenCount: 0,
          status: 'active',
          devMode: opts.devMode,
          projectName: opts.projectName,
        };
        ownSessionsRef.current.add(item.id);
        if (desktop) setPendingDraft(item.id);
        selectionVersion.current++;
        setSessions(prev => [item, ...prev]);
        setActiveSessionId(item.id);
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

  const selectSession = (id: string) => {
    if (id === activeSessionId) return;
    selectionVersion.current++;
    setShowComposerModels(false);
    setActiveSessionId(id);
    loadSessionMessages(id);
    setIsLoading(false);
    setStatusMessage(null);


  };

  // A companion notification opens its conversation with `?session=`; on an
  // already-open chat page that changes the query without a remount.
  const sessionParam = useSearchParams().get('session');
  const newSessionParam = useSearchParams().get('new');
  useEffect(() => {
    if (!mounted || newSessionParam !== '1') return;
    const params = new URLSearchParams(window.location.search);
    if (desktop && pendingDraft) params.set('session', pendingDraft);
    else if (!creatingSession.current) setShowNewSessionDialog(true);
    params.delete('new');
    router.replace(`/chat${params.size ? `?${params}` : ''}`);
  }, [mounted, newSessionParam, router, desktop, pendingDraft]);
  useEffect(() => {
    if (mounted && sessionParam) selectSession(sessionParam);
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [sessionParam]);

  const deleteSession = async (id: string) => {
    clearPendingDraft(id);
    // Track locally so polling doesn't resurrect the session
    deletedSessionsRef.current.add(id);

    try {
      await api.delete(`/sessions/${id}`);
    } catch (err) {
      console.error('Failed to delete session:', err);
    }

    setSessions(prev => prev.filter(s => s.id !== id));
    setSessionStates(prev => {
      const next = new Map(prev);
      next.delete(id);
      return next;
    });

    if (activeSessionId === id) {
      const remaining = sessions.filter(s => s.id !== id);
      if (remaining.length > 0) selectSession(remaining[0].id);
      else clearActiveSelection();
    }
  };

  const renameSession = async (id: string, title: string) => {
    try {
      await api.patch(`/sessions/${id}`, { title });
      setSessions(prev => prev.map(s => s.id === id ? { ...s, title } : s));
    } catch {}
  };

  const togglePinSession = async (id: string, pinned: boolean) => {
    try {
      await api.patch(`/sessions/${id}`, { pinned });
      setSessions(prev => prev.map(s => s.id === id ? { ...s, pinned } : s));
    } catch (err) {
      console.error('Failed to update keep flag:', err);
    }
  };

  /** Create a chat of this tab's own and open it. Returns its id (null when the server answered without one). */
  const createOwnSession = async (title: string): Promise<string | null> => {
    const result = await api.post<{ id: string; title: string; updatedAt: string; messageCount: number; status: string }>('/sessions', {
      channelType: 'webchat',
      channelId: `chat-${Date.now().toString(36)}`,
      title,
    });
    if (!result?.id) return null;
    ownSessionsRef.current.add(result.id);
    const item: SessionInfo = {
      id: result.id,
      title: result.title || 'New Chat',
      updatedAt: result.updatedAt || new Date().toISOString(),
      messageCount: 0,
      tokenCount: 0,
      status: 'active',
    };
    setSessions(prev => [item, ...prev]);
    setActiveSessionId(result.id);
    updateSessionState(result.id, () => newSessionState());
    return result.id;
  };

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
    inlineUiAction?: { action: InlineUiSendAction; sent: () => void; notSent: (reason: string) => void; refused: (reason: string) => void };
  }) => {
    let sid = activeSessionId;
    // Snapshot edit-and-continue attachments for this turn; cleared once sent.
    let fileRefs: Array<{ path: string; version?: string; protectionLevel?: 1 | 2 | 3 | 4 }> | undefined = attachedFiles.length ? attachedFiles : undefined;
    // Chat/work split override: 'auto' → no override (heuristic decides).
    const outputModeOverride = outputMode === 'auto' ? undefined : outputMode === 'chat' ? 'inline' : 'file';

    // Auto-create a session if none is active
    if (!sid) {
      try {
        sid = await createOwnSession(userInput.slice(0, 100) || 'New Chat');
      } catch (error) {
        console.error('Failed to create session:', error);
        return;
      }
    }

    if (!sid) return; // Should not happen — session creation above handles this

    if (attachments?.length) {
      try {
        if (attachments.length + (fileRefs?.length ?? 0) > 10) throw new Error('Attach at most 10 files per message.');
        const result = await api.upload<{ uploaded: Array<{ path: string; name: string }> }>(
          `/sessions/${sid}/attachments`, attachments.map(attachment => attachment.file));
        fileRefs = [...(fileRefs ?? []), ...result.uploaded.map(file => ({ path: file.path }))];
        userInput = [userInput, ...result.uploaded.map(file => `Attached file: ${file.path}`)].filter(Boolean).join('\n\n');
      } catch (error) {
        updateSessionState(sid, prev => ({ ...prev, messages: [...prev.messages, {
          id: Date.now().toString(), role: 'system', content: `Attachment upload failed: ${error instanceof Error ? error.message : String(error)}. Please attach the files again.`, timestamp: new Date(),
        }] }));
        return;
      }
    }

    if (fileRefs?.length && options?.attachmentProtectionLevel !== undefined) {
      fileRefs = fileRefs.map(file => ({ ...file, protectionLevel: options.attachmentProtectionLevel }));
    }

    const userMessage: ChatMessageData = {
      id: Date.now().toString(),
      role: 'user',
      content: userInput,
      timestamp: new Date(),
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
      ...(desktop ? { turnId: crypto.randomUUID() } : {}),
      // A session the server has not seen yet is created in this workspace.
      ...(activeWorkspace ? { workspaceId: activeWorkspace.id } : {}),
      ...(fileRefs ? { fileRefs } : {}),
      ...(outputModeOverride ? { outputMode: outputModeOverride } : {}),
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
    // What the server would refuse, said before sending: a message over the
    // length limit is refused, and a frame over the size cap closes the socket.
    const refusal = userInput.length > CHAT_MESSAGE_MAX_CHARS
      ? `it is ${userInput.length.toLocaleString()} characters and the limit is ${CHAT_MESSAGE_MAX_CHARS.toLocaleString()}. Shorten it, or attach the text as a file.`
      : gateway.frameTooLarge(frame);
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

    loadingBeforeSendRef.current = isLoading;
    changeActivity(sid, previous => previous?.status === 'queued' ? previous : { ...previous, status: 'working', detail: undefined });
    setIsLoading(true);

    // The gateway is the primary transport. Not signed in yet (reconnecting)
    // → wait up to 10 s for it, then send. This avoids a race where we fall
    // back to REST mid-connect, fire a 30 s+ root agent request against a
    // proxy with a shorter timeout, and see a transient "Request failed" pop
    // up while the real answer is still streaming in over the connection that
    // finally came back. Every tab of this user sees the turn's events.
    const chatSend = () => {
      pendingSendRef.current = { sid, turnId: frame.turnId };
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

    // REST fallback (gateway unavailable). It declares no `renders` (the tab
    // cannot hear the turn's events), and carries no interactive-answer
    // reports: they wait for the next message sent over the gateway. It sends
    // no `channel` either, so the turn is unattended (`channelCanPrompt`): an
    // action that needs approval is refused, not asked — this tab could not
    // hear the request, and the model is told so in the tool result.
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
      const result = await api.post<{
        response: string;
        outcome?: string;
        notStarted?: boolean;
        sessionId: string;
        agentId?: string;
        classification?: { type: string };
        metadata?: MessageMetadata;
        media?: unknown;
      }>('/chat', { message: userInput, sessionId: sid, fileRefs, outputMode: outputModeOverride });
      if (fileRefs) setAttachedFiles([]);

      const responseSid = result.sessionId || sid;
      if (responseSid) {
        clearPendingDraft(responseSid);
        changeActivity(responseSid, () => responseActivity(result));
      }
      if (responseSid) {
        updateSessionState(responseSid, (prev) => ({
          ...prev,
          messages: [...prev.messages, {
            id: (Date.now() + 1).toString(),
            role: 'assistant',
            content: result.response,
            timestamp: new Date(),
            agentId: result.agentId,
            classification: result.classification?.type,
            metadata: result.metadata,
            ...withMedia(mediaFromResult(result.media)),
          }],
        }));

        if (result.sessionId && !activeSessionId) {
          setActiveSessionId(result.sessionId);
          setSessions(prev => {
            if (prev.find(s => s.id === result.sessionId)) return prev;
            return [{ id: result.sessionId, title: 'New Chat', updatedAt: new Date().toISOString(), messageCount: 0, tokenCount: 0, status: 'active' }, ...prev];
          });
        }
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

      if (sid && !backendReachable) {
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

    setIsLoading(false);
    setStatusMessage(null);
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
  const voiceActive = realtimeMode && !!activeSessionId;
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

  const toggleRealtimeMode = async () => {
    setVoiceStartError(null);
    if (voiceActive) {
      setRealtimeMode(false);
      return;
    }
    // No chat open yet: the conversation starts one.
    if (!activeSessionId) {
      try {
        await createOwnSession('Voice conversation');
      } catch (error) {
        setVoiceStartError(`The voice conversation could not start: ${error instanceof Error ? error.message : String(error)}`);
        return;
      }
    }
    setRealtimeMode(true);
  };

  // Tell the backend when this session enters/leaves voice mode, so the
  // root agent's propose-then-confirm gate + lifecycle narration apply. On a
  // session switch, turn voice OFF for the previous session first so its flag
  // isn't left set in the root agent. Only a session this tab turned on is
  // ever turned off: a tab without voice must not end another tab's.
  // Re-sent after a reconnect: the server clears a connection's voice mode
  // when the connection closes.
  const prevVoiceSessionRef = useRef<string | null>(null);
  useEffect(() => {
    if (gatewayStatus !== 'connected') return;
    const prev = prevVoiceSessionRef.current;
    if (prev && (prev !== activeSessionId || !realtimeMode)) {
      gateway.send({ type: 'voice.set', on: false, sessionId: prev });
    }
    if (realtimeMode && activeSessionId) {
      gateway.send({ type: 'voice.set', on: true, sessionId: activeSessionId });
    }
    prevVoiceSessionRef.current = realtimeMode ? activeSessionId : null;
  }, [gateway, gatewayStatus, realtimeMode, activeSessionId]);

  const closeCompactSessions = useCallback(() => {
    setShowCompactSessions(false);
    requestAnimationFrame(() => compactSessionButtonRef.current?.focus());
  }, []);

  useEffect(() => {
    if (!showCompactSessions) return;
    const drawer = compactSessionDrawerRef.current;
    if (!drawer) return;

    const active = activeSessionId
      ? drawer.querySelector<HTMLElement>(`[data-session-id="${CSS.escape(activeSessionId)}"]`)
      : null;
    const first = drawer.querySelector<HTMLElement>('button:not([disabled]), input:not([disabled])');
    requestAnimationFrame(() => (active ?? first)?.focus());

    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === 'Escape') {
        event.preventDefault();
        closeCompactSessions();
        return;
      }
      if (event.key !== 'Tab') return;
      const focusable = Array.from(drawer.querySelectorAll<HTMLElement>(
        'button:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex="-1"])',
      )).filter((element) => element.offsetParent !== null);
      if (focusable.length === 0) return;
      const firstFocusable = focusable[0];
      const lastFocusable = focusable[focusable.length - 1];
      if (event.shiftKey && document.activeElement === firstFocusable) {
        event.preventDefault();
        lastFocusable.focus();
      } else if (!event.shiftKey && document.activeElement === lastFocusable) {
        event.preventDefault();
        firstFocusable.focus();
      }
    };

    document.addEventListener('keydown', onKeyDown);
    return () => document.removeEventListener('keydown', onKeyDown);
  }, [activeSessionId, closeCompactSessions, showCompactSessions]);

  const isCompanionChat = !!companionSessionId && activeSessionId === companionSessionId;
  const activeSessionTitle = isCompanionChat ? 'Companion chat' : activeSessionId
    ? sessions.find((session) => session.id === activeSessionId)?.title || 'Untitled work'
    : 'Choose a conversation';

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

  return (
    <div className="workspace-chat h-full flex relative">
      {sessionListError && <div role="status" className="absolute z-20 bottom-2 left-2 rounded border border-warning bg-surface p-3 text-sm">
        Sessions unavailable. {sessionListError} <button className="underline" onClick={() => void loadSessions()}>Retry sessions</button>
      </div>}
      {/* New session dialog */}
      <NewSessionDialog
        open={showNewSessionDialog}
        onClose={() => setShowNewSessionDialog(false)}
        onCreate={handleCreateSession}
      />

      {/* Left panel — Session list */}
      <div className="workspace-sessions w-56 border-r border-outline-variant/10 shrink-0 bg-surface-container-low">
        <SessionList
          sessions={sessions}
          statuses={sessionStatuses}
          companion={activeWorkspace?.kind === 'personal' && companionChat.data ? { sessionId: companionSessionId ?? null } : undefined}
          activeSessionId={activeSessionId}
          onSelect={selectSession}
          onCreate={createSession}
          onDelete={deleteSession}
          onRename={renameSession}
          onTogglePin={togglePinSession}
          retentionDays={retentionDays}
        />
      </div>

      {showCompactSessions && (
        <div className="compact-session-drawer fixed inset-0 z-50">
          <button
            type="button"
            aria-label="Close conversations"
            tabIndex={-1}
            className="absolute inset-0 bg-black/60"
            onClick={closeCompactSessions}
          />
          <div
            ref={compactSessionDrawerRef}
            role="dialog"
            aria-modal="true"
            aria-label="Conversations"
            className="relative h-full w-[min(20rem,85vw)] border-r border-outline-variant bg-surface-container-low shadow-2xl"
          >
            <SessionList
              sessions={sessions}
              statuses={sessionStatuses}
              companion={activeWorkspace?.kind === 'personal' && companionChat.data ? { sessionId: companionSessionId ?? null } : undefined}
              activeSessionId={activeSessionId}
              onSelect={(id) => {
                selectSession(id);
                closeCompactSessions();
              }}
              onCreate={() => {
                closeCompactSessions();
                createSession();
              }}
              onDelete={deleteSession}
              onRename={renameSession}
              onTogglePin={togglePinSession}
              retentionDays={retentionDays}
              onClose={closeCompactSessions}
            />
          </div>
        </div>
      )}

      {/* Center — Messages + Input */}
      <div className="workspace-conversation flex-1 flex flex-col min-w-0 min-h-0">
        <section className="session-chat-header" aria-label="Conversation header">
        <div className="session-title-row">
          <h1
            className="desktop-session-title min-w-0 flex-1 truncate text-base font-semibold text-on-surface"
            data-testid="current-session-title"
            title={activeSessionTitle}
          >
            {activeSessionTitle}
          </h1>
          <button
            ref={compactSessionButtonRef}
            type="button"
            className="compact-session-button min-w-0 flex-1 truncate text-left text-base font-semibold text-on-surface"
            aria-label={`Switch conversation: ${activeSessionTitle}`}
            aria-haspopup="dialog"
            aria-expanded={showCompactSessions}
            onClick={() => setShowCompactSessions(true)}
          >
            <span className="text-primary" aria-hidden>&gt; </span>
            {activeSessionTitle}
          </button>
          {!isCompanionChat && companionSessionId && <button type="button" onClick={() => selectSession(companionSessionId)} className="session-companion-shortcut inline-flex items-center gap-1 text-xs text-secondary whitespace-nowrap"><Sparkles className="h-3.5 w-3.5" aria-hidden />Companion</button>}
          <button type="button" onClick={createSession} className="text-xs text-primary whitespace-nowrap">New work</button>
        </div>
        <EnvironmentSelector key={`environment-${activeSessionId ?? 'new'}`} sessionId={activeSessionId} running={isLoading} />
        {isCompanionChat && <section aria-label="Companion chat identity" className="border-b border-secondary/30 bg-secondary-container px-4 py-3">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="flex items-center gap-2 text-sm font-medium text-secondary"><Sparkles className="h-4 w-4" aria-hidden />Your cross-project coordinator</p>
            <Link href="/companion" className="text-xs text-secondary underline">Goals & supervision settings</Link>
          </div>
          <p className="mt-1 text-xs text-on-surface-variant">Plan work, follow your projects, or save an idea for later. You can also work directly in any session chat.</p>
          <p className="mt-1 text-xs text-on-surface-variant">{companionChat.data?.modelName} · {companionChat.data?.enabled ? 'Supervision enabled' : 'Supervision disabled'}</p>
        </section>}
        {activeSessionId && <div className="session-tools-row">
          <SessionCost sessionId={activeSessionId} />
          <SkillUsage key={`skills-${activeSessionId}`} sessionId={activeSessionId} running={isLoading} />
        </div>}
        </section>
        {activeSessionId && historyErrors[activeSessionId] && <div role="status" data-testid="chat-sync-status"
          className="mx-4 my-2 rounded border border-outline-variant/30 bg-surface-container px-3 py-2 text-xs text-on-surface-variant">
          <p>{historyErrors[activeSessionId]}</p>
          <button disabled={historyErrors[activeSessionId].startsWith('Chat sync is taking a short pause')}
            className="mt-1 text-primary underline disabled:opacity-50" onClick={() => void loadSessionMessages(activeSessionId)}>Retry sync</button>
        </div>}
        {desktop && activeSessionId && (
          <ChatActivityStrip
            key={activeSessionId}
            sessionId={activeSessionId}
            connected={connectionStatus === 'connected'}
            loading={isLoading}
            agents={trackedAgents}
            activity={activityBySession[activeSessionId]}
            requests={activityRequests}
            onOpenFile={setOpenFilePath}
            onReview={reviewActiveRequest}
          />
        )}
        {/* Message timeline */}
        <InlineUiProvider host={inlineUiHost}>
          <MessageTimeline
            key={activeSessionId ?? 'new'}
            messages={messages}
            trackedAgents={trackedAgents}
            teams={teams}
            fileChanges={activeState?.fileChanges}
            isLoading={isLoading}
            companionName={companionPersona?.name || 'Octipus'}
            companionAppearance={companionPersona?.appearance}
            connected={connectionStatus === 'connected'}
            waitingForInput={!!activeSessionId && [...permissions, ...approvals].some((request) => request.sessionId === activeSessionId)}
            listening={voiceActive && realtime.state === 'listening'}
            statusMessage={statusMessage}
            streamingText={isLoading && streaming?.sessionId === activeSessionId ? streaming.text : null}
            onOpenFile={setOpenFilePath}
            sessionId={activeSessionId ?? undefined}
            transcriptPositions={positions === NO_TRANSCRIPT_POSITIONS ? undefined : positions}
            historyReady={!!activeSessionId && appliedMessageLoadsRef.current.has(activeSessionId)}
            separateActivity={desktop && !!activeSessionId}
          />
        </InlineUiProvider>

        {/* Permission / approval banner — sits directly above the prompt
            input so the user doesn't have to hunt for it at the viewport
            bottom (which used to leave a big empty gap between chat
            content and the floating banner). The component is inline
            for /chat; other pages still use the floating version via
            app-shell. */}
        {desktop ? activeSessionId && <div ref={reviewRequestRef} role="group" tabIndex={-1} aria-label="Requests for this conversation" className="shrink-0 min-[1100px]:order-2">
          <GlobalPermissionBanner inline sessionId={activeSessionId} />
        </div> : <GlobalPermissionBanner inline />}

        {/* After a complex, successful run: the offer to distil it into a skill. */}
        {desktop ? <div className="min-[1100px]:order-2">
          <DistillNudge key={activeSessionId ?? 'none'} sessionId={activeSessionId}
            refreshKey={activeSessionId ? distillNudgeRefresh[activeSessionId] ?? 0 : 0} hidden={isLoading} />
        </div> : <DistillNudge key={activeSessionId ?? 'none'} sessionId={activeSessionId}
          refreshKey={activeSessionId ? distillNudgeRefresh[activeSessionId] ?? 0 : 0} hidden={isLoading} />}

        {/* Prompt input */}
        <div className={`border-t border-outline-variant/10 bg-surface-container p-3 ${desktop ? 'min-[1100px]:order-3' : ''}`}>
          {/* Edit-and-continue attachments (left) + chat/work-split toggle (right). */}
          <div className="mb-2 flex flex-wrap items-center gap-1.5">
            {attachedFiles.map((f) => (
              <span
                key={f.path}
                title={`${f.path} — the agent's next reply will see this file's current contents`}
                className="flex items-center gap-1 rounded-full border border-outline-variant/30 bg-surface-container-high px-2 py-0.5 text-xs text-on-surface-variant"
              >
                <Paperclip className="h-3 w-3 shrink-0 text-primary" />
                <span className="max-w-[12rem] truncate font-mono">{f.path.split(/[/\\]/).pop()}</span>
                <button
                  type="button"
                  onClick={() => setAttachedFiles((prev) => prev.filter((p) => p.path !== f.path))}
                  title="Remove attachment"
                  className="rounded-full p-0.5 hover:bg-surface-container-highest hover:text-on-surface"
                >
                  <X className="h-3 w-3" />
                </button>
              </span>
            ))}
            {/* Chat/work split (Thread 3): force where the next answer lands. */}
            <div className="ml-auto flex items-center gap-0.5 rounded-md border border-outline-variant/30 p-0.5">
              {(['auto', 'chat', 'file'] as const).map((m) => (
                <button
                  key={m}
                  type="button"
                  onClick={() => setOutputMode(m)}
                  title={
                    m === 'auto'
                      ? 'Auto — let the assistant choose chat vs a file'
                      : m === 'chat'
                        ? 'Always answer in chat'
                        : 'Always produce an editable file'
                  }
                  className={`rounded px-2 py-0.5 text-[11px] capitalize ${outputMode === m ? 'bg-primary text-on-primary' : 'text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface'}`}
                >
                  {m}
                </button>
              ))}
            </div>
          </div>
          {desktop && activeSessionId && <div className="border-t border-outline-variant/30 px-3 py-1 text-xs">
            <div className="flex items-center gap-2">
              <button type="button" className="rounded px-2 py-1 text-primary hover:bg-surface-container-high"
                aria-expanded={showComposerModels} onClick={() => setShowComposerModels(value => !value)}>Session models</button>
            </div>
            {showComposerModels && <div className="max-h-64 space-y-3 overflow-auto p-2">
              <Link href="/models" className="text-primary underline">Model defaults and providers</Link>
              <SessionModelControlsPanel key={activeSessionId} sessionId={activeSessionId} />
            </div>}
          </div>}
          <PromptInput
            onSend={sendMessage}
            sessionId={activeSessionId}
            hasAttachedFiles={attachedFiles.length > 0}
            composerRef={composerRef}
            /* The new-session dialog is a choice that is not yet made: a message
               sent while it is open auto-creates its own session, and confirming
               the dialog then adds a second, empty one. A running turn does not
               block: the server delivers the message to it as guidance. */
            disabled={showNewSessionDialog}
            sendBlocked={!destinationReady}
            placeholder={showNewSessionDialog ? 'Choose a session type first...' : isCompanionChat ? 'Plan work, check progress, or park an idea...' : !destinationReady ? 'Type while the session loads…' : activeSessionId ? 'Send a message or change direction...' : 'Create a session to start chatting'}
            voiceError={voiceStartError}
            voiceAvailable={voiceAvailable}
            realtimeMode={voiceActive}
            realtimeState={realtime.state}
            realtimePartial={realtime.partial}
            realtimeError={realtime.error}
            realtimeSpeaks={realtime.speaks}
            onInterruptRealtime={realtime.interrupt}
            // Voice is the `voice` module's (docs/MODULES.md): off, no toggle.
            onToggleRealtimeMode={voiceOn ? () => { void toggleRealtimeMode(); } : undefined}
          />
        </div>
      </div>

      {/* In-chat file view — split-pane beside the chat (Thread 2). Opens as a
          third column so the user can watch the agent work in the file while
          chatting; the right sidebar auto-collapses to make room. reloadSignal
          bumps when the agent writes this path, so the panel live-refreshes. */}
      {openFilePath && activeSessionId && (
        <div className="workspace-file-view flex min-h-0 min-w-[24rem] flex-1 flex-col border-l border-outline-variant/10">
          <FileViewer
            key={`${activeSessionId}:${openFilePath}`}
            sessionId={activeSessionId}
            path={openFilePath}
            onClose={() => setOpenFilePath(null)}
            onAttach={attachFile}
            reloadSignal={(activeState?.fileChanges ?? []).filter((fc) => fc.path.replace(/\\/g, '/') === openFilePath.replace(/\\/g, '/')).length}
          />
        </div>
      )}

      {/* Right panel — single SidePanel containing: Connection & Model →
          Session Stats → Swarm Tree. Agent Activity was removed; SwarmTree
          replaces it as the canonical live view. */}
      {(
        <div className="workspace-inspector w-80 border-l border-outline-variant/50 shrink-0 bg-surface-container-low flex flex-col overflow-y-auto">
          <MonitorPanel key={`monitors-${activeSessionId ?? 'new'}`} sessionId={activeSessionId} />
          <LearningPanel sessionId={activeSessionId} />
          <WorkPlanPanel key={activeSessionId ?? 'new'} sessionId={activeSessionId} running={isLoading} onPlanMode={enabled => { void sendMessage(enabled ? '/plan on' : '/plan off'); }} />
          <ContextPanel key={`context-${activeSessionId ?? 'new'}`} sessionId={activeSessionId} running={isLoading} onCompact={() => { void sendMessage('/compact'); }} />
          {showSidePanel && <details open className="border-t border-outline-variant/50 p-4"><summary className="cursor-pointer text-sm text-on-surface-variant">Activity & settings</summary>
          <SidePanel
            totalTokens={sessionTotalTokens}
            maxTokenBudget={maxTokenBudget}
            trackedAgents={trackedAgents}
            teams={teams}
            sessionFiles={activeState?.fileChanges}
            onOpenFile={setOpenFilePath}
            connectionStatus={connectionStatus}
            swarmSessionId={activeSessionId}
            swarmEvents={swarmEvents}
            swarmDurationMs={swarmDurationMs}
            onSwarmHydratedTotals={(totals) => {
              if (!activeSessionId) return;
              // Seed session totals on cold reload: prefer the hydrated sum
              // (authoritative historical state) over whatever in-memory
              // counter happened to survive page navigation.
              updateSessionState(activeSessionId, (prev) => ({
                ...prev,
                totalTokens: totals.tokens,
                swarmDurationMs: totals.durationMs,
              }));
            }}
          />
          </details>}
        </div>
      )}

      {/* Side panel toggle */}
      <button
        onClick={() => setShowSidePanel(!showSidePanel)}
        className="hidden xl:block absolute bottom-3 right-3 p-1.5 rounded-lg bg-surface-container-highest shadow-xs ring-1 ring-outline-variant/10 text-on-surface-variant hover:text-on-surface z-10 cursor-pointer"
        title={showSidePanel ? 'Hide activity settings' : 'Show activity settings'}
      >
        {showSidePanel ? <PanelRightClose className="w-4 h-4" /> : <PanelRight className="w-4 h-4" />}
      </button>
    </div>
  );
}
