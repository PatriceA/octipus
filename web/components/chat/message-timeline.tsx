'use client';

import { STEER_BADGE, STOP_AND_SEND_AFTER_MS, type SteerState } from '@/lib/follow-up';
import type { CompanionAppearance, CompanionIdentity } from '../../../src/shared/companion';
import {
  Bell,
  CheckCircle,
  ChevronDown,
  ChevronRight,
  FileEdit,
  FilePlus,
  FileText,
  FileX,
  GitBranch,
  Loader2,
  Pencil,
  RotateCcw,
  Users,
  Volume2,
  Wrench,
  XCircle,
  Zap,
} from 'lucide-react';
import Link from 'next/link';
import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { compareTimelineEntries } from '../../../src/shared/timeline-order';
import { agentCompletionLabel, type AgentCompletionReason } from '../../../src/shared/agent-completion';
import type { ToolInputPreview, ToolResultPreview } from '../../../src/shared/work-stream';
import { inlineUiFallbackText } from '../../../src/shared/inline-ui/fence';
import { type InlineUiViewAction, type JsonObject, valueToText } from '../../../src/shared/inline-ui/view';
import { CompanionAvatar, type CompanionState } from '@/components/companion/companion-avatar';
import DiffView from '@/components/chat/diff-view';
import { EditMessage } from '@/components/chat/edit-message';
import { TurnMediaList } from '@/components/chat/turn-media';
import { WebSources } from '@/components/chat/web-sources';
import { McpApps } from '@/components/chat/mcp-app';
import type { McpAppCall } from '../../../src/shared/mcp-apps';
import { UserAttachments } from '@/components/chat/user-attachments';
import { AssistantContent, StreamingContent } from '@/components/chat/inline-ui/content';
import { type SelfChange, SelfChangeLine } from '@/components/chat/self-change-line';
import { CopyButton, Markdown, MarkdownFileSession } from '@/components/ui/markdown-renderer';
import { fmtUsd, type LimitRefusal, periodWord, resetLabel, scopeLabel } from '@/lib/spend-budgets';
import { initials } from '@/lib/rooms';
import type { TurnMedia } from '@/lib/turn-media';
import { shownText, type UserAttachment } from '../../../src/shared/user-attachments';
import { isStoredMessageId } from '../../../src/shared/chat-reconciliation';
import { cn } from '@/lib/utils';

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

export interface MessageMetadata {
  model?: string;
  tokens?: number;
  latencyMs?: number;
  cached?: boolean;
  /** The turn was refused by a spend budget or quota (backend `ResponseMetadata.limit`). */
  limit?: LimitRefusal;
}

export interface ChatMessageData {
  companion?: CompanionIdentity;
  companionName?: string;
  id: string;
  role: 'user' | 'assistant' | 'system' | 'narration' | 'progress';
  content: string;
  timestamp: Date;
  agentId?: string;
  classification?: string;
  metadata?: MessageMetadata;
  /**
   * Who posted it, in a room (a shared chat of a space): other members'
   * posts sit on the left with their name and initials, mine on the right.
   * Absent in a private chat, where every user message is mine.
   */
  author?: { name: string; mine: boolean };
  /** Sent, not yet stored by the server (a room post awaiting its echo). */
  pending?: boolean;
  /** Sent from an interactive answer's suggestion (its chip). */
  fromInlineUi?: boolean;
  /** An answer from a view's button (`metadata.inlineUiAction`): its values show under the chip. */
  inlineUiAction?: Pick<InlineUiViewAction, 'blockId' | 'name' | 'context'>;
  /** A reply received in this open tab, never reconstructed from history. */
  arrivedLiveAt?: number;
  /**
   * An answer: the turn it ends, in the tab that saw it end (the gateway and
   * REST may both bring it). A user message: the turn this tab sent it for,
   * until its stored row is known.
   */
  turnId?: string;
  /** The stored row of an answer that arrived live. */
  messageId?: string;
  activityOnly?: boolean;
  monitorWake?: boolean;
  /** A guest link's guest wrote it, under this name; the owner sent it. */
  fromGuest?: string;
  /**
   * Images and speech the turn made for the person, shown under the answer:
   * live from the turn result's `media`, on reload from the row's
   * `metadata.attachments` (`source: 'assistant'`). See `@/lib/turn-media`.
   */
  media?: TurnMedia[];
  /** The apps the turn's tool calls came with (`metadata.mcpApps`). */
  apps?: McpAppCall[];
  /** The files the person sent with this message. See `@/lib/user-attachments`. */
  attachments?: UserAttachment[];
  /** Sent into a running turn (steering v2, S7): whether the agent has read it. */
  steer?: SteerState;
  /** The `turnId` its steer receipts are matched by (kept after `turnId` is cleared). */
  steerTurn?: string;
  /** When this tab's steer started waiting to be read (ms): Stop & send after a while (S4 step 4). */
  steerSince?: number;
  /** No Stop & send: a CLI took the steer (it may have read it), or one was refused. */
  steerHanded?: boolean;
  /** A Stop & send for it was asked and not yet answered. */
  steerStopping?: boolean;
}

/** Stop the running turn so a steer that has waited too long runs now. */
export type StopAndSendSteer = (message: ChatMessageData) => void;

/**
 * Sends `text` in place of the user's own `message`, which leaves the chat
 * with everything after it. Answers why it was not sent, if it was not.
 */
export type ResendMessage = (message: ChatMessageData, text: string) => Promise<string | undefined>;

/** Not a command, a view's answer or a room post: those are more than their text. */
function isReplaceable(message: ChatMessageData): boolean {
  return message.role === 'user' && !message.author && !message.inlineUiAction && !message.monitorWake && !message.fromGuest
    && isStoredMessageId(message.id) && !message.content.startsWith('/');
}

/**
 * The question "Try again" answers anew, and the message its button is under:
 * the one answer that ends the chat, or the question when its turn left none
 * (failed, stopped). Undefined when something else came after the answer,
 * such as a reminder, which would leave the chat with it.
 */
export function questionToRetry(messages: readonly ChatMessageData[]): { question: ChatMessageData; under: string } | undefined {
  let answer: ChatMessageData | undefined;
  for (let i = messages.length - 1; i >= 0; i--) {
    const message = messages[i];
    if (message.activityOnly || (message.role !== 'user' && message.role !== 'assistant')) continue;
    if (message.role === 'user') return isReplaceable(message) ? { question: message, under: (answer ?? message).id } : undefined;
    if (answer) return undefined;
    answer = message;
  }
  return undefined;
}

export interface TrackedAgent {
  id: string;
  role: string;
  /** The turn's root agent — Octipus itself, not a specialist it spawned. */
  root?: boolean;
  model: string;
  status: 'running' | 'completed' | 'failed' | 'stopped';
  completionReason?: AgentCompletionReason;
  toolCalls: Array<{
    id: string;
    name: string;
    argsSummary?: string;
    /** Filled by the `tool_call_complete` event (Phase 5). */
    status?: string;
    durationMs?: number;
    resultPreview?: string;
    error?: string;
    /** Rich work-stream fields (Thread 1) — human title + structured preview. */
    title?: string;
    input?: ToolInputPreview;
    result?: ToolResultPreview;
  }>;
  startTime: number;
  endTime?: number;
  durationMs?: number;
  totalTokens?: number;
  iterations?: number;
  error?: string;
  parentAgentId?: string;
  teamId?: string;
  stageName?: string;
}

export interface TeamState {
  id: string;
  memberIds: string[];
  status: 'running' | 'completed';
  durationMs?: number;
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

const ROLE_COLORS: Record<string, string> = {
  companion: 'border-primary bg-primary-container/30',
  rootAgent: 'border-purple-400 bg-purple-900/20',
  research: 'border-accent/60 bg-accent-container/60',
  coding: 'border-tertiary/60 bg-tertiary-container/60',
  review: 'border-warning/60 bg-warning-container/60',
  design: 'border-pink-400 bg-pink-900/20',
  devops: 'border-warning/60 bg-warning-container/60',
  security: 'border-error/60 bg-error-container/60',
  data: 'border-cyan-400 bg-cyan-900/20',
  ai: 'border-indigo-400 bg-indigo-900/20',
  qa: 'border-teal-400 bg-teal-900/20',
  finance: 'border-emerald-400 bg-emerald-900/20',
  automation: 'border-amber-400 bg-amber-900/20',
  pm: 'border-violet-400 bg-violet-900/20',
  writing: 'border-rose-400 bg-rose-900/20',
  communication: 'border-sky-400 bg-sky-900/20',
  general: 'border-gray-400 bg-surface-container-highest',
};

const ROLE_BADGE_COLORS: Record<string, string> = {
  companion: 'bg-purple-900/40 text-primary',
  rootAgent: 'bg-purple-900/40 text-primary',
  research: 'bg-primary-container/60 text-primary',
  coding: 'bg-tertiary-container/60 text-tertiary',
  review: 'bg-warning-container/60 text-warning',
  design: 'bg-pink-900/40 text-error',
  devops: 'bg-warning-container/60 text-warning',
  security: 'bg-error-container/60 text-error',
  data: 'bg-cyan-900/40 text-primary',
  ai: 'bg-indigo-900/40 text-primary',
  qa: 'bg-teal-900/40 text-tertiary',
  finance: 'bg-emerald-900/40 text-tertiary',
  automation: 'bg-amber-900/40 text-warning',
  pm: 'bg-violet-900/40 text-primary',
  writing: 'bg-rose-900/40 text-error',
  communication: 'bg-sky-900/40 text-sky-300',
  general: 'bg-surface-container-highest text-on-surface-variant',
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

export function formatDuration(ms: number): string {
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(1)}s`;
  const mins = Math.floor(ms / 60_000);
  const secs = Math.round((ms % 60_000) / 1000);
  return `${mins}m ${secs}s`;
}

function getRoleColor(role: string): string {
  return ROLE_COLORS[role] ?? ROLE_COLORS.general;
}

function getRoleBadgeColor(role: string): string {
  return ROLE_BADGE_COLORS[role] ?? ROLE_BADGE_COLORS.general;
}

// ---------------------------------------------------------------------------
// ElapsedTimer
// ---------------------------------------------------------------------------

export function ElapsedTimer({ startTime, active = true }: { startTime: number; active?: boolean }) {
  // Stopwatch seed — intentionally time-based and re-synced every 100ms by the
  // interval below; an inactive (completed) timer must still show its frozen
  // elapsed, so the initial value has to read the clock.
  // eslint-disable-next-line react-hooks/purity
  const [elapsed, setElapsed] = useState(Date.now() - startTime);

  useEffect(() => {
    if (!active) return;
    const id = setInterval(() => setElapsed(Date.now() - startTime), 100);
    return () => clearInterval(id);
  }, [startTime, active]);

  return <span className="tabular-nums text-xs text-on-surface-variant">{formatDuration(elapsed)}</span>;
}

// ---------------------------------------------------------------------------
// MessageContent — markdown rendered via the shared <Markdown> component
// (web/components/ui/markdown-renderer.tsx), so chat, research, documents and
// notes all render markdown identically.
// ---------------------------------------------------------------------------

function MessageContent({ content, untrusted, onOpenFile }: { content: string; untrusted?: boolean; onOpenFile?: (path: string) => void }) {
  return <Markdown content={content} untrusted={untrusted} onOpenFile={onOpenFile} />;
}

// ---------------------------------------------------------------------------
// LimitRefusalCard — a turn refused by a spend budget or quota. Names the
// budget, the limit, the spend and the reset time instead of a bare error.
// ---------------------------------------------------------------------------

function LimitRefusalCard({ limit, fallback }: { limit: LimitRefusal; fallback: string }) {
  if (limit.code !== 'SPEND_BUDGET_EXCEEDED') {
    return (
      <div data-testid="limit-refusal" data-code={limit.code} className="border border-warning/50 bg-warning-container/40 rounded-xs px-4 py-3 text-sm text-on-surface">
        <p className="font-medium text-warning flex items-center gap-1.5"><XCircle className="h-4 w-4" aria-hidden /> Quota reached</p>
        <p className="mt-1 text-on-surface-variant">{fallback}</p>
      </div>
    );
  }
  const r = limit.reason;
  const scope = scopeLabel({ scopeKind: r.scopeKind, scopeRef: r.scopeRef });
  return (
    <div data-testid="limit-refusal" data-code={limit.code} className="border border-error/50 bg-error-container/40 rounded-xs px-4 py-3 text-sm text-on-surface space-y-1">
      <p className="font-medium text-error flex items-center gap-1.5">
        <XCircle className="h-4 w-4" aria-hidden /> Agents are paused — spend budget reached
      </p>
      <p>
        {scope.charAt(0).toUpperCase() + scope.slice(1)} {periodWord(r.period)} budget of{' '}
        <strong>{fmtUsd(r.limitUsd)}/{r.period}</strong> is reached: <strong>{fmtUsd(r.spentUsd)}</strong> spent this {r.period}.
      </p>
      <p className="text-on-surface-variant text-xs">
        {r.resetsAt && <span suppressHydrationWarning>Resets {resetLabel(r.resetsAt)}. </span>}
        Ask an admin to raise the limit. <Link href="/#budgets" className="text-primary underline">See your budgets</Link>
      </p>
    </div>
  );
}

// ---------------------------------------------------------------------------
// MessageBubble
// ---------------------------------------------------------------------------

const assistantBubbleClass = 'bg-surface-container border border-outline-variant/10 px-4 py-3 rounded-2xl rounded-tl-md shadow-xs text-on-surface min-w-0';

/** The same author, avatar and message frame during streaming and after completion. */
function AssistantMessageFrame({ name, appearance, own, state, animated, streaming = false, children }: {
  name: string; appearance?: CompanionAppearance; own?: boolean; state: CompanionState; animated: boolean; streaming?: boolean; children: ReactNode;
}) {
  return <div className="chat-assistant-frame flex gap-3 py-1.5 group" data-role="assistant" data-streaming={streaming || undefined} data-testid={streaming ? 'companion-activity' : undefined}>
    <div className="chat-assistant-avatar shrink-0 mt-1"><CompanionAvatar own={own} appearance={appearance} state={state} animated={animated} /></div>
    <div className="flex flex-col gap-1 min-w-0 flex-1">
      <div className="chat-assistant-name flex max-w-[calc(100%-1.5rem)] items-center gap-2 text-[11px] text-on-surface-variant">
        <span className="truncate">{name}</span>
        {state === 'done' && <span className="chat-reply-arrived inline-flex shrink-0 items-center gap-1 text-xs text-primary">
          <CheckCircle size={14} aria-hidden /> Reply received
        </span>}
      </div>
      {children}
    </div>
  </div>;
}

/** Longest value a chip shows; the full value is in its tooltip. */
const ACTION_VALUE_CHARS = 40;
const ACTION_VALUES_SHOWN = 8;

/** The values a view's answer sent, as compact `key: value` chips: what the user sees is what went out (S6). */
function InlineUiActionValues({ context, align = 'end' }: { context: JsonObject; align?: 'start' | 'end' }) {
  const entries = Object.entries(context);
  if (entries.length === 0) return null;
  return (
    <ul className={cn('flex flex-wrap gap-1 max-w-[min(32rem,85vw)] px-1', align === 'end' ? 'justify-end' : 'justify-start')} aria-label="Values sent" data-testid="inline-ui-action-values">
      {entries.slice(0, ACTION_VALUES_SHOWN).map(([key, value]) => {
        const full = valueToText(value);
        const shown = full.length > ACTION_VALUE_CHARS ? `${full.slice(0, ACTION_VALUE_CHARS - 1)}…` : full;
        return (
          <li key={key} title={`${key}: ${full}`} className="max-w-full truncate rounded-full border border-outline-variant/50 bg-surface-container px-2 py-0.5 text-[10px] text-on-surface-variant">
            <span className="text-on-surface">{key}</span>: {shown}
          </li>
        );
      })}
      {entries.length > ACTION_VALUES_SHOWN && <li className="text-[10px] text-on-surface-variant">+{entries.length - ACTION_VALUES_SHOWN} more</li>}
    </ul>
  );
}

/**
 * Stop & send under a steer still unread after {@link STOP_AND_SEND_AFTER_MS}
 * (S4 step 4): the agent is busy, usually with a tool. Only when asked.
 */
function SteerStopAndSend({ since, stopping, onClick }: { since: number; stopping: boolean; onClick: () => void }) {
  const [due, setDue] = useState(() => Date.now() - since >= STOP_AND_SEND_AFTER_MS);
  useEffect(() => {
    if (due) return;
    const timer = setTimeout(() => setDue(true), Math.max(0, since + STOP_AND_SEND_AFTER_MS - Date.now()));
    return () => clearTimeout(timer);
  }, [due, since]);
  if (!due) return null;
  return (
    <button type="button" data-testid="steer-stop-and-send" disabled={stopping}
      title="The agent has not read this yet. Stop the running turn and send this message now."
      onClick={onClick}
      className="px-1 text-[11px] font-medium text-primary transition-colors hover:text-on-surface disabled:opacity-60">
      {stopping ? 'Stopping…' : 'Stop & send'}
    </button>
  );
}

function MessageBubble({ message, retry, sessionId, untrusted, onOpenFile, onResend, onRetry, onBranch, onStopAndSend, companionName, companionAppearance, ownCompanion, motionPaused }: { message: ChatMessageData; retry?: ChatMessageData; sessionId?: string; untrusted?: boolean; onOpenFile?: (path: string) => void; onResend?: ResendMessage; onRetry?: (question: ChatMessageData) => void; onBranch?: (message: ChatMessageData) => void; onStopAndSend?: StopAndSendSteer; companionName: string; companionAppearance?: CompanionAppearance; ownCompanion: boolean; motionPaused: boolean }) {
  const { role, content, timestamp, classification, metadata } = message;
  const timeStr = new Date(timestamp).toLocaleTimeString();
  // Only a freshly mounted reply celebrates. Reopening a session must not
  // replay arrival gestures on its previously received messages.
  const [freshArrival] = useState(() => message.arrivedLiveAt !== undefined
    && Date.now() - message.arrivedLiveAt < 1500);
  const [editing, setEditing] = useState(false);
  const editButton = useRef<HTMLButtonElement>(null);

  const retryButton = retry && onRetry && (
    <button type="button" onClick={() => onRetry(retry)}
      title={`Answers the question again. ${role === 'assistant' ? 'This answer leaves the chat. ' : ''}Changes already made to files or elsewhere stay.`}
      className="flex items-center gap-1 text-[11px] text-on-surface-variant transition-colors hover:text-on-surface">
      <RotateCcw className="h-3.5 w-3.5" aria-hidden="true" />Try again
    </button>
  );

  const branchButton = onBranch && !message.author && (role === 'assistant' || isStoredMessageId(message.id)) && (
    <button type="button" onClick={() => onBranch(message)}
      title="Starts a new chat with the conversation up to here. This chat stays as it is; both work with the same files."
      className="flex items-center gap-1 text-[11px] text-on-surface-variant opacity-0 transition-[color,opacity] hover:text-on-surface group-hover:opacity-100 group-focus-within:opacity-100 [@media(hover:none)]:opacity-100">
      <GitBranch className="h-3.5 w-3.5" aria-hidden="true" />Branch
    </button>
  );

  if (message.monitorWake) {
    return (
      <details className="group min-w-0 rounded-lg bg-surface-container-low text-xs text-on-surface-variant">
        <summary className="flex cursor-pointer list-none items-center gap-2 rounded-lg px-3 py-2 hover:bg-surface-container focus-visible:outline focus-visible:outline-primary [&::-webkit-details-marker]:hidden">
          <Bell size={14} className="shrink-0" aria-hidden="true" />
          <span className="min-w-0 flex-1 truncate font-medium">Monitor woke this session</span>
          <ChevronDown size={14} className="shrink-0 group-open:rotate-180" aria-hidden="true" />
        </summary>
        <pre tabIndex={0} role="region" aria-label="Monitor wake-up details" className="m-0 max-h-52 overflow-auto whitespace-pre-wrap border-t border-outline-variant px-3 py-2 [overflow-wrap:anywhere]">{content}</pre>
      </details>
    );
  }

  if (role === 'progress') {
    return (
      <div className="flex gap-3 py-2" data-testid="room-progress">
        <CompanionAvatar size={28} appearance={message.companion?.appearance} />
        <div className="min-w-0 border-l-2 border-primary/30 pl-3 text-sm text-on-surface-variant">
          <p className="mb-1 text-[11px]">{message.companion ? `${message.companion.name} · ${message.companion.ownerName}’s companion` : 'Octipus'} · update</p>
          <MessageContent content={content} untrusted={untrusted} onOpenFile={onOpenFile} />
          <p className="mt-1 text-[10px] opacity-60">{timeStr}</p>
        </div>
      </div>
    );
  }

  if (role === 'system') {
    return (
      <div className="flex justify-center py-2">
        <div className="text-center text-sm italic text-on-surface-variant max-w-lg px-4 py-2 rounded-lg bg-surface-container/60">
          <MessageContent content={content} untrusted={untrusted} onOpenFile={onOpenFile} />
          <p className="text-[10px] mt-1 text-on-surface-variant/60">{timeStr}</p>
        </div>
      </div>
    );
  }

  if (role === 'narration') {
    return (
      <div className="flex justify-center py-1 group">
        <div className="inline-flex items-center gap-2 text-xs italic text-on-surface-variant/70 max-w-lg px-3 py-1 rounded-full bg-surface-container/30 border border-outline-variant/10">
          <Volume2 className="h-3 w-3 shrink-0 opacity-60" aria-hidden="true" />
          <span className="whitespace-pre-wrap">{content}</span>
          <span className="text-[10px] text-on-surface-variant/40 opacity-0 group-hover:opacity-100 transition-opacity">{timeStr}</span>
        </div>
      </div>
    );
  }

  const files = role === 'user' && message.attachments?.length && sessionId ? message.attachments : undefined;
  const text = shownText(content, files);

  if (role === 'user' && message.author && !message.author.mine) {
    // Another member's post in a room: left, with their initials and name.
    return (
      <div className="flex gap-3 py-1.5 group" data-role="user" data-author={message.author.name}>
        <div className="shrink-0 mt-4">
          <div
            aria-hidden
            className="h-7 w-7 rounded-full bg-surface-container-highest border border-outline-variant/40 flex items-center justify-center text-[10px] font-semibold text-on-surface"
          >
            {initials(message.author.name)}
          </div>
        </div>
        <div className="flex flex-col items-start gap-0.5 min-w-0">
          <span className="text-[11px] text-on-surface-variant px-1">{message.author.name}</span>
          {message.fromInlineUi && (
            <span className="text-[10px] text-on-surface-variant px-1" data-testid="from-inline-ui">from an interactive answer</span>
          )}
          {message.inlineUiAction && <InlineUiActionValues context={message.inlineUiAction.context} align="start" />}
          {files && <UserAttachments attachments={files} sessionId={sessionId!} onOpenFile={onOpenFile} align="start" />}
          {(text || !files) && <div className="bg-surface-container-high text-on-surface px-4 py-2.5 rounded-2xl rounded-tl-md shadow-xs">
            <p className="whitespace-pre-wrap text-sm">{text}</p>
          </div>}
          <span className="text-[10px] text-on-surface-variant/60 px-1 opacity-0 group-hover:opacity-100 transition-opacity">
            {timeStr}
          </span>
        </div>
      </div>
    );
  }

  if (role === 'user') {
    const canEdit = onResend && isReplaceable(message);
    return (
      <div className="flex justify-end py-1.5 group" data-role="user" data-author={message.author?.name} data-pending={message.pending || undefined}>
        <div className="chat-user-message flex min-w-0 flex-col items-end gap-0.5">
          {message.fromGuest && (
            <span className="text-[10px] font-medium text-on-surface-variant px-1" data-testid="from-guest">from a guest · {message.fromGuest}</span>
          )}
          {message.fromInlineUi && (
            <span className="text-[10px] text-on-surface-variant px-1" data-testid="from-inline-ui">from an interactive answer</span>
          )}
          {message.inlineUiAction && <InlineUiActionValues context={message.inlineUiAction.context} />}
          {files && <UserAttachments attachments={files} sessionId={sessionId!} onOpenFile={onOpenFile} />}
          {editing && canEdit ? (
            <EditMessage text={text} hasFiles={!!files} onSend={draft => onResend(message, draft)}
              onCancel={() => { setEditing(false); requestAnimationFrame(() => editButton.current?.focus()); }} />
          ) : (text || !files) && <div className={cn('chat-user-bubble bg-linear-to-r from-primary to-primary-container text-on-primary px-4 py-2.5 rounded-2xl rounded-br-md shadow-xs', message.pending && 'opacity-60')}>
            <p className="whitespace-pre-wrap text-sm">{text}</p>
          </div>}
          {message.steer && (
            <span data-testid="steer-badge" data-state={message.steer}
              className={cn('px-1 text-[10px]', message.steer === 'unconfirmed' ? 'text-warning' : 'text-on-surface-variant')}>
              {STEER_BADGE[message.steer]}
            </span>
          )}
          {message.steer === 'waiting' && !message.steerHanded && message.steerSince !== undefined && onStopAndSend && (
            <SteerStopAndSend since={message.steerSince} stopping={!!message.steerStopping} onClick={() => onStopAndSend(message)} />
          )}
          {!editing && <div className={cn('flex items-center gap-2 px-1 transition-opacity', !retryButton && 'opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 [@media(hover:none)]:opacity-100')}>
            <span className="text-[10px] text-on-surface-variant/60">{timeStr}</span>
            {canEdit && (
              <button ref={editButton} type="button" aria-label="Edit message" onClick={() => setEditing(true)}
                className="flex items-center gap-1 text-[11px] text-on-surface-variant transition-colors hover:text-on-surface">
                <Pencil className="h-3.5 w-3.5" aria-hidden="true" />Edit
              </button>
            )}
            {retryButton}
            {branchButton}
          </div>}
        </div>
      </div>
    );
  }

  // assistant
  return (
    // `data-role` is the only thing here a test can key on: the role is
    // otherwise expressed as layout and colour. Without it, checking that an
    // answer arrived means matching page text — which matches the question the
    // moment it is echoed into the transcript.
    <AssistantMessageFrame
      name={message.companion ? `${message.companion.name} · ${message.companion.ownerName}’s companion` : message.companionName ?? companionName}
      appearance={message.companion || message.companionName ? message.companion?.appearance : companionAppearance}
      own={ownCompanion && !message.companion}
      state={metadata?.limit ? 'interrupted' : freshArrival ? 'done' : 'idle'} animated={freshArrival && !motionPaused}
    >
        {metadata?.limit ? (
          <LimitRefusalCard limit={metadata.limit} fallback={content} />
        ) : (
          <div className={assistantBubbleClass} data-testid="assistant-message-body">
            {/* Interactive answers render as blocks between the markdown parts. */}
            <AssistantContent content={content} untrusted={untrusted} onOpenFile={onOpenFile} />
          </div>
        )}

        {/* The turn's images and speech; their files are read from this session. */}
        {message.media?.length && sessionId ? (
          <TurnMediaList media={message.media} sessionId={sessionId} onOpenFile={onOpenFile} />
        ) : null}

        {message.apps && sessionId ? <McpApps apps={message.apps} sessionId={sessionId} live={!!message.arrivedLiveAt} /> : null}

        {/* Metadata bar */}
        <div className="flex items-center gap-2 px-1 flex-wrap">
          {content.trim() && !metadata?.limit && (
            <CopyButton text={inlineUiFallbackText(content)} label="Copy answer" className="text-[11px] text-on-surface-variant" />
          )}
          {retryButton}
          {branchButton}
          <span className="text-[10px] text-on-surface-variant/60 opacity-0 group-hover:opacity-100 transition-opacity">
            {timeStr}
          </span>

          {classification && classification !== 'casual' && (
            <span className="text-[10px] px-1.5 py-0.5 rounded-full bg-surface-container-high text-on-surface-variant font-medium">
              {classification}
            </span>
          )}

          {metadata?.model && (
            <span className="text-[10px] text-on-surface-variant/60">{metadata.model}</span>
          )}

          {metadata?.tokens != null && (
            <span className="text-[10px] text-on-surface-variant/60">
              <Zap className="inline h-2.5 w-2.5 mr-0.5" />
              {metadata.tokens} tok
            </span>
          )}

          {metadata?.latencyMs != null && (
            <span className="text-[10px] text-on-surface-variant/60">
              {formatDuration(metadata.latencyMs)}
            </span>
          )}

          {metadata?.cached && (
            <span className="text-[10px] text-on-surface-variant/60">
              <Volume2 className="inline h-2.5 w-2.5 mr-0.5" />
              cached
            </span>
          )}
        </div>
    </AssistantMessageFrame>
  );
}

// ---------------------------------------------------------------------------
// AgentActivityInline
// ---------------------------------------------------------------------------

type ToolCall = TrackedAgent['toolCalls'][number];

// Structured result preview (Thread 1) — picks a renderer per result `kind` so
// the user sees a diff / exit code / file list / image / text excerpt instead
// of a truncated one-line JSON blob. A `file` result is click-to-open in the
// in-chat file view (Thread 2) when `onOpenFile` is wired.
function ToolResultPreviewView({ result, onOpenFile }: { result: ToolResultPreview; onOpenFile?: (path: string) => void }) {
  switch (result.kind) {
    case 'empty':
      return null;
    case 'text':
      return (
        <>
          {result.webSources && <WebSources preview={result.webSources} />}
          <pre className="mt-1 max-h-40 overflow-auto rounded bg-surface-container-lowest border border-outline-variant px-2 py-1 text-[11px] font-mono text-on-surface whitespace-pre-wrap">
            {result.text}{result.truncated ? '\n…' : ''}
          </pre>
        </>
      );
    case 'exit':
      return (
        <div className="mt-1 max-h-40 overflow-auto rounded bg-surface-container-lowest border border-outline-variant text-[11px] font-mono">
          <div className={cn('px-2 py-0.5', result.ok ? 'text-tertiary' : 'text-error')}>
            exit {result.code}
          </div>
          {result.tail && (
            <pre className="px-2 py-1 text-on-surface whitespace-pre-wrap border-t border-outline-variant">{result.tail}</pre>
          )}
        </div>
      );
    case 'list':
      return (
        <ul className="mt-1 max-h-40 overflow-auto rounded bg-surface-container-lowest border border-outline-variant px-2 py-1 text-[11px] font-mono text-on-surface space-y-px">
          {result.items.map((item, i) => (
            <li key={i} className="truncate" title={item}>{item}</li>
          ))}
          {result.total != null && result.total > result.items.length && (
            <li className="text-on-surface-variant italic">…{result.total - result.items.length} more</li>
          )}
        </ul>
      );
    case 'diff':
      return (
        <div className="mt-1">
          {(result.added > 0 || result.removed > 0) && (
            <div className="mb-0.5 flex gap-2 px-1 font-mono text-[10px]">
              <span className="text-tertiary">+{result.added}</span>
              <span className="text-error">−{result.removed}</span>
            </div>
          )}
          <DiffView patch={result.patch} className="max-h-40 py-1" />
        </div>
      );
    case 'file': {
      const label = (
        <>
          <FileText className="h-3 w-3 shrink-0" />
          <span className="truncate" title={result.path}>{result.path.replace(/\\/g, '/').split('/').slice(-2).join('/')}</span>
          {result.bytes != null && <span className="text-on-surface-variant">({result.bytes}B)</span>}
        </>
      );
      return onOpenFile ? (
        <button
          type="button"
          onClick={() => onOpenFile(result.path)}
          title={`Open ${result.path}`}
          className="mt-1 flex w-full items-center gap-1.5 rounded-xs px-1 py-0.5 text-left text-[11px] font-mono text-primary hover:bg-surface-container hover:underline"
        >
          {label}
        </button>
      ) : (
        <div className="mt-1 flex items-center gap-1.5 px-1 text-[11px] text-on-surface-variant font-mono">
          {label}
        </div>
      );
    }
    case 'image':
      return (
        // Dynamic tool-result image (data: URL or artifact ref) — next/image
        // would force `unoptimized`/domain config here for no benefit.
        <img
          src={result.ref}
          alt="tool result"
          className="mt-1 max-h-40 rounded border border-white/10 object-contain"
        />
      );
  }
}

// `terminal` = the owning agent has finished. A finished agent will never
// send another result, so a status-less row must NOT keep spinning (P1.5) —
// show a neutral completed dot instead.
function statusDot(status?: string, terminal?: boolean) {
  if (status === 'error') return <XCircle className="h-3 w-3 shrink-0 text-error" />;
  if (status === 'cancelled') return <XCircle className="h-3 w-3 shrink-0 text-warning" />;
  if (status === 'ok' || status === 'completed') return <CheckCircle className="h-3 w-3 shrink-0 text-tertiary" />;
  if (terminal) return <CheckCircle className="h-3 w-3 shrink-0 text-on-surface-variant/50" />;
  return <Loader2 className="h-3 w-3 shrink-0 animate-spin text-primary" />;
}

// One tool call in the expanded list: a human title (falls back to the raw
// name), an inline input subject / args summary as a secondary line, a
// duration, and a collapsible result preview.
export function ToolCallRow({ tc, onOpenFile, terminal }: { tc: ToolCall; onOpenFile?: (path: string) => void; terminal?: boolean }) {
  const [open, setOpen] = useState(false);
  const label = tc.title || tc.name;
  // Secondary line: the input subject (Thread 1) or the CLI args summary
  // (e.g. codex "git status -sb") — the raw command was previously never shown.
  const secondary = tc.input?.value ?? tc.argsSummary;
  const showSecondary = secondary && secondary !== label;
  const result = tc.result?.kind !== 'empty' ? tc.result : undefined;
  const hasPreview = !!(result || tc.error || tc.resultPreview);
  const metadata = <>
    {statusDot(tc.status, terminal)}
    <span className="text-on-surface/80 truncate" title={secondary}>{label}</span>
    {tc.durationMs != null && (
      <span className="text-on-surface-variant/60 tabular-nums shrink-0">{formatDuration(tc.durationMs)}</span>
    )}
  </>;
  return (
    <div className="text-[11px]">
      {hasPreview ? (
        <button type="button" aria-expanded={open} onClick={() => setOpen(value => !value)}
          className="flex min-h-7 w-full cursor-pointer items-center gap-1.5 rounded text-left hover:bg-surface-container-high focus-visible:outline-2 focus-visible:outline-primary">
          {metadata}
          {open
            ? <ChevronDown aria-hidden className="ml-auto h-3 w-3 shrink-0 text-on-surface-variant" />
            : <ChevronRight aria-hidden className="ml-auto h-3 w-3 shrink-0 text-on-surface-variant" />}
        </button>
      ) : <div className="flex items-center gap-1.5 py-0.5">{metadata}</div>}
      {showSecondary && (
        <div className="ml-[18px] truncate font-mono text-[10px] text-on-surface-variant/70" title={secondary}>
          {secondary}
        </div>
      )}
      {open && (
        <div className="ml-4">
          {tc.error ? <pre className="mt-1 max-h-40 overflow-auto rounded border border-error/20 bg-error-container/20 px-2 py-1 text-[11px] text-error whitespace-pre-wrap [overflow-wrap:anywhere]">{tc.error}</pre>
            : result ? <ToolResultPreviewView result={result} onOpenFile={onOpenFile} />
              : <pre className="mt-1 max-h-40 overflow-auto rounded bg-surface-container px-2 py-1 text-[11px] whitespace-pre-wrap [overflow-wrap:anywhere]">{tc.resultPreview}</pre>}
        </div>
      )}
    </div>
  );
}

function AgentActivityInline({ agent, onOpenFile }: { agent: TrackedAgent; onOpenFile?: (path: string) => void }) {
  const [toolsOpen, setToolsOpen] = useState(false);
  const completionLabel = agent.status === 'completed'
    ? agentCompletionLabel(agent.completionReason)
    : undefined;

  const statusIcon =
    agent.status === 'running' ? (
      <Loader2 className="h-3.5 w-3.5 animate-spin text-primary" />
    ) : agent.status === 'completed' ? (
      <CheckCircle className="h-3.5 w-3.5 text-tertiary" />
    ) : (
      <XCircle className="h-3.5 w-3.5 text-error" />
    );

  const durationMs =
    agent.durationMs ?? (agent.endTime != null ? agent.endTime - agent.startTime : undefined);

  return (
    <div
      className={cn(
        'my-1.5 mx-8 rounded-lg border-l-[3px] px-3 py-2 text-xs transition-colors',
        getRoleColor(agent.role)
      )}
    >
      <div className="flex items-center gap-2 flex-wrap">
        {statusIcon}

        <span className={cn('px-1.5 py-0.5 rounded-md font-medium text-[11px]', getRoleBadgeColor(agent.role))}>
          {agent.role === 'companion' ? 'Companion' : agent.role === 'companion' ? 'Companion' : agent.role}
        </span>

        <span className="text-on-surface-variant">{agent.model}</span>

        {agent.status === 'running' ? (
          <ElapsedTimer startTime={agent.startTime} active={agent.status === 'running'} />
        ) : durationMs != null ? (
          <span className="text-on-surface-variant tabular-nums">{formatDuration(durationMs)}</span>
        ) : null}

        {agent.totalTokens != null && (
          <span className="text-on-surface-variant">
            <Zap className="inline h-2.5 w-2.5 mr-0.5" />
            {agent.totalTokens} tok
          </span>
        )}

        {agent.iterations != null && (
          <span
            className="text-on-surface-variant"
            title="Model inference cycles reported by this agent"
          >
            {agent.iterations} model turns
          </span>
        )}

        {agent.error && (
          <span className="text-error truncate max-w-[300px]" title={agent.error}>
            {agent.error}
          </span>
        )}

        {completionLabel && (
          <span className="text-warning" role="status">{completionLabel}</span>
        )}

        {agent.toolCalls.length > 0 && (
          <button
            type="button"
            onClick={() => setToolsOpen((v) => !v)}
            className="flex items-center gap-0.5 text-on-surface-variant hover:text-on-surface ml-auto cursor-pointer"
            title={`${agent.toolCalls.length} tool call${agent.toolCalls.length === 1 ? '' : 's'}`}
          >
            <Wrench className="h-3 w-3" />
            {agent.toolCalls.length}
            {toolsOpen ? <ChevronDown className="h-3 w-3" /> : <ChevronRight className="h-3 w-3" />}
          </button>
        )}
      </div>

      {toolsOpen && agent.toolCalls.length > 0 && (
        <div className="mt-1.5 space-y-0.5 border-t border-outline-variant/20 pt-1.5">
          {agent.toolCalls.map((tc) => (
            <ToolCallRow key={tc.id} tc={tc} onOpenFile={onOpenFile} terminal={agent.status !== 'running'} />
          ))}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// TeamActivityInline
// ---------------------------------------------------------------------------

function TeamActivityInline({
  teamId,
  members,
  status,
  durationMs,
  onOpenFile,
}: {
  teamId: string;
  members: TrackedAgent[];
  status: string;
  durationMs?: number;
  onOpenFile?: (path: string) => void;
}) {
  const [expanded, setExpanded] = useState(true);

  const statusIcon =
    status === 'running' ? (
      <Loader2 className="h-3.5 w-3.5 animate-spin text-primary" />
    ) : (
      <CheckCircle className="h-3.5 w-3.5 text-tertiary" />
    );

  return (
    <div className="my-2 mx-8 rounded-lg border border-outline-variant/10 bg-surface-container/30 overflow-hidden">
      <button
        onClick={() => setExpanded(!expanded)}
        className="w-full flex items-center gap-2 px-3 py-2 text-xs hover:bg-surface-container-high/50 transition-colors"
      >
        {statusIcon}
        <Users className="h-3.5 w-3.5 text-on-surface-variant" />
        <span className="font-medium">Team</span>
        <span className="text-on-surface-variant">{members.length} agents</span>

        {durationMs != null && (
          <span className="text-on-surface-variant tabular-nums">{formatDuration(durationMs)}</span>
        )}

        <span className="ml-auto">
          {expanded ? (
            <ChevronDown className="h-3.5 w-3.5 text-on-surface-variant" />
          ) : (
            <ChevronRight className="h-3.5 w-3.5 text-on-surface-variant" />
          )}
        </span>
      </button>

      {expanded && (
        <div className="px-1 pb-2 space-y-0.5">
          {members.map((agent) => (
            <AgentActivityInline key={agent.id} agent={agent} onOpenFile={onOpenFile} />
          ))}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// FileChangesInline — shows file changes grouped by agent
// ---------------------------------------------------------------------------

const FILE_ACTION_ICONS: Record<string, { icon: typeof FileText; color: string; label: string }> = {
  write: { icon: FilePlus, color: 'text-tertiary', label: 'created' },
  create: { icon: FilePlus, color: 'text-tertiary', label: 'created' },
  edit: { icon: FileEdit, color: 'text-warning', label: 'modified' },
  append: { icon: FileEdit, color: 'text-warning', label: 'modified' },
  delete: { icon: FileX, color: 'text-error', label: 'deleted' },
  move: { icon: FileEdit, color: 'text-primary', label: 'moved' },
  copy: { icon: FilePlus, color: 'text-primary', label: 'copied' },
  create_dir: { icon: FilePlus, color: 'text-tertiary', label: 'created dir' },
};

function FileDiffView({ change }: { change: FileChange }) {
  const hasContent = change.content !== undefined || change.oldContent !== undefined;
  if (!hasContent) return null;

  const isEdit = change.action === 'edit' && change.oldContent !== undefined && change.content !== undefined;

  if (isEdit) {
    // Show inline diff: old lines in red, new lines in green
    const oldLines = change.oldContent!.split('\n');
    const newLines = change.content!.split('\n');
    return (
      <div className="mt-1 rounded bg-surface-container-lowest border border-outline-variant overflow-auto max-h-48 text-xs font-mono">
        {oldLines.map((line, i) => (
          <div key={`old-${i}`} className="px-2 py-px bg-error-container text-on-error-container whitespace-pre">
            <span className="select-none mr-2">-</span>{line}
          </div>
        ))}
        {newLines.map((line, i) => (
          <div key={`new-${i}`} className="px-2 py-px bg-tertiary-container text-on-tertiary-container whitespace-pre">
            <span className="select-none mr-2">+</span>{line}
          </div>
        ))}
      </div>
    );
  }

  // Write/create: show new content in green
  if (change.content !== undefined) {
    const lines = change.content.split('\n');
    return (
      <div className="mt-1 rounded bg-surface-container-lowest border border-outline-variant overflow-auto max-h-48 text-xs font-mono">
        {lines.map((line, i) => (
          <div key={i} className="px-2 py-px bg-tertiary-container text-on-tertiary-container whitespace-pre">
            <span className="select-none mr-2">+</span>{line}
          </div>
        ))}
      </div>
    );
  }

  return null;
}

function FileChangesInline({ group }: { group: FileChangeGroup }) {
  const [expanded, setExpanded] = useState(false);
  const [expandedDiffs, setExpandedDiffs] = useState<Set<string>>(new Set());

  // Deduplicate by path (keep latest action)
  const uniqueChanges = new Map<string, FileChange>();
  for (const change of group.changes) {
    uniqueChanges.set(change.path, change);
  }
  const changes = Array.from(uniqueChanges.values());

  const toggleDiff = (path: string) => {
    setExpandedDiffs(prev => {
      const next = new Set(prev);
      if (next.has(path)) next.delete(path);
      else next.add(path);
      return next;
    });
  };

  return (
    <div className="ml-9 my-1">
      <button
        onClick={() => setExpanded(!expanded)}
        className="flex items-center gap-2 text-xs text-on-surface-variant hover:text-on-surface cursor-pointer py-1"
      >
        <FileText className="w-3.5 h-3.5" />
        <span className="font-medium text-on-surface/70">
          {group.agentRole}
        </span>
        <span>{changes.length} file{changes.length !== 1 ? 's' : ''} changed</span>
        {expanded ? <ChevronDown className="w-3 h-3" /> : <ChevronRight className="w-3 h-3" />}
      </button>

      {expanded && (
        <div className="ml-5 mt-1 space-y-1">
          {changes.map((change, i) => {
            const info = FILE_ACTION_ICONS[change.action] || FILE_ACTION_ICONS.write;
            const Icon = info.icon;
            const shortPath = change.path.replace(/\\/g, '/').split('/').slice(-3).join('/');
            const hasDiff = change.content !== undefined || change.oldContent !== undefined;
            const diffOpen = expandedDiffs.has(change.path);
            return (
              <div key={`${change.path}-${i}`}>
                <div
                  className={cn(
                    'flex items-center gap-2 text-xs py-0.5',
                    hasDiff && 'cursor-pointer hover:text-on-surface',
                  )}
                  onClick={hasDiff ? () => toggleDiff(change.path) : undefined}
                >
                  <Icon className={cn('w-3 h-3 shrink-0', info.color)} />
                  <span className="font-mono text-on-surface/80 truncate" title={change.path}>{shortPath}</span>
                  <span className="text-on-surface-variant">({info.label})</span>
                  {hasDiff && (
                    diffOpen
                      ? <ChevronDown className="w-3 h-3 text-on-surface-variant ml-auto" />
                      : <ChevronRight className="w-3 h-3 text-on-surface-variant ml-auto" />
                  )}
                </div>
                {hasDiff && diffOpen && <FileDiffView change={change} />}
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}

// ---------------------------------------------------------------------------
// MessageTimeline (main export)
// ---------------------------------------------------------------------------

export interface FileChange {
  path: string;
  action: string;
  agentId: string;
  agentRole: string;
  timestamp: string;
  content?: string;     // new content (for writes)
  oldContent?: string;  // old content (for edits - old_string)
}

interface FileChangeGroup {
  agentId: string;
  agentRole: string;
  changes: FileChange[];
  timestamp: number;
}

export interface TranscriptPosition {
  top: number;
  following: boolean;
  /** The message at the top edge and how far its top is from it. */
  anchor?: MessageAnchor;
}

interface MessageAnchor {
  id: string;
  offset: number;
}

/** The first message reaching below the top edge of the transcript. */
function anchorAt(scroller: HTMLElement): MessageAnchor | undefined {
  const edge = scroller.getBoundingClientRect().top;
  for (const row of scroller.querySelectorAll<HTMLElement>('[data-message-id]')) {
    const box = row.getBoundingClientRect();
    if (box.bottom > edge) return { id: row.dataset.messageId!, offset: box.top - edge };
  }
}

/** Scroll `anchor` back to where it was; false when its message is not there. */
function scrollToAnchor(scroller: HTMLElement, anchor: MessageAnchor): boolean {
  const row = scroller.querySelector<HTMLElement>(`[data-message-id="${CSS.escape(anchor.id)}"]`);
  if (!row) return false;
  scroller.scrollTop += row.getBoundingClientRect().top - scroller.getBoundingClientRect().top - anchor.offset;
  return true;
}

interface MessageTimelineProps {
  /** Whether older messages can be loaded above these; absent when there are none. */
  older?: 'more' | 'loading' | 'failed';
  onLoadOlder?: () => void;
  transcriptPositions?: Map<string, TranscriptPosition>;
  /** The message a link opened the transcript at: marked. */
  linkedMessageId?: string;
  historyReady?: boolean;
  separateActivity?: boolean;
  avatarMotionPaused?: boolean;
  /** Public room activity; answer deltas keep their existing audience. */
  companionActivity?: { name: string; appearance?: CompanionAppearance; own?: boolean; state: CompanionState; label: string };
  ownCompanion?: boolean;
  companionAppearance?: CompanionAppearance;
  companionName?: string;
  connected?: boolean;
  waitingForInput?: boolean;
  listening?: boolean;
  messages: ChatMessageData[];
  trackedAgents: Map<string, TrackedAgent>;
  teams?: Map<string, TeamState>;
  fileChanges?: FileChange[];
  /** What turns changed about the assistant itself; needs `sessionId`. */
  selfChanges?: SelfChange[];
  isLoading: boolean;
  statusMessage: string | null;
  /** Reply text streamed so far; shown in place of the spinner label while the turn runs. */
  streamingText?: string | null;
  /** Open a file (by resolved path) in the in-chat file view (Thread 2). */
  onOpenFile?: (path: string) => void;
  /** Edit and resend of the user's own messages; without it they offer none. Keep it stable. */
  onResend?: ResendMessage;
  /** Answers the user's own last question again; without it no answer offers that. Keep it stable. */
  onRetry?: (question: ChatMessageData) => void;
  /** Starts a new chat with the conversation up to a message; without it no message offers that. Keep it stable. */
  onBranch?: (message: ChatMessageData) => void;
  /** Stop & send for this tab's steer that waits too long unread (S4 step 4). Keep it stable. */
  onStopAndSend?: StopAndSendSteer;
  /** The session the messages belong to: an answer's media is read from its files. */
  sessionId?: string;
  /** The empty state's text (default "Start a conversation"). */
  emptyLabel?: string;
  /**
   * The messages come from another install (a room of a space hosted
   * there): their markdown loads no image and links nothing of this
   * install (`Markdown`'s `untrusted`).
   */
  untrusted?: boolean;
}

// The timeline re-renders on every streamed token (the streaming text is one
// of its props). Memoized rows skip that render when their own data has not
// changed, so only the in-progress reply is parsed rather than every message in
// the conversation.
const MemoMessageBubble = memo(MessageBubble);
const MemoAgentActivityInline = memo(AgentActivityInline);
const MemoTeamActivityInline = memo(TeamActivityInline);
const MemoFileChangesInline = memo(FileChangesInline);

type TimelineEntry =
  | { kind: 'message'; data: ChatMessageData; sortKey: number }
  | { kind: 'agent'; data: TrackedAgent; sortKey: number }
  | { kind: 'team'; data: { teamId: string; members: TrackedAgent[]; status: string; durationMs?: number }; sortKey: number }
  | { kind: 'file_changes'; data: FileChangeGroup; sortKey: number }
  | { kind: 'self_change'; data: SelfChange; sortKey: number };

const NO_TEAMS = new Map<string, TeamState>();

export default function MessageTimeline({
  messages,
  trackedAgents,
  teams = NO_TEAMS,
  fileChanges,
  selfChanges,
  isLoading,
  statusMessage,
  streamingText,
  onOpenFile,
  onResend,
  onRetry,
  onBranch,
  onStopAndSend,
  sessionId,
  transcriptPositions,
  linkedMessageId,
  historyReady,
  older,
  onLoadOlder,
  separateActivity = false,
  avatarMotionPaused,
  emptyLabel = 'Start a conversation',
  untrusted = false,
  companionName = 'Octipus',
  companionAppearance,
  companionActivity,
  ownCompanion = false,
  connected = true,
  waitingForInput = false,
  listening = false,
}: MessageTimelineProps) {
  const scrollRef = useRef<HTMLDivElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  const savedPosition = sessionId ? transcriptPositions?.get(sessionId) : undefined;
  const [showScrollBtn, setShowScrollBtn] = useState(savedPosition?.following === false);
  const isNearBottomRef = useRef(savedPosition?.following ?? true);
  const pending = useRef(savedPosition?.following === false ? savedPosition : null);
  const olderRef = useRef<HTMLDivElement>(null);
  const anchorRef = useRef(savedPosition?.anchor);
  const firstId = messages[0]?.id;
  const shownFirstId = useRef(firstId);
  const [localMotionPaused, setMotionPaused] = useState(false);
  const motionPaused = avatarMotionPaused ?? localMotionPaused;

  const backgroundWorkRunning = Array.from(trackedAgents.values()).some(agent => agent.status === 'running')
    || Array.from(teams.values()).some(team => team.status === 'running');

  // Build unified timeline — only when its inputs change, not per token.
  const retry = useMemo(() => questionToRetry(messages), [messages]);

  const timeline = useMemo(() => {
    const entries: TimelineEntry[] = [];

    // Messages
    for (const msg of messages) {
      entries.push({
        kind: 'message',
        data: msg,
        sortKey: new Date(msg.timestamp).getTime(),
      });
    }

    // Agents that are not part of a team — positioned at their actual start time.
    // The secondary sort (kindOrder: message=0, agent=1) ensures agents appear
    // after any message with the same timestamp.
    const teamMemberIds = new Set<string>();
    Array.from(teams.values()).forEach((team) => {
      for (const memberId of team.memberIds) {
        teamMemberIds.add(memberId);
      }
    });

    Array.from(trackedAgents.values()).forEach((agent) => {
      if (!agent.teamId && !teamMemberIds.has(agent.id)) {
        entries.push({
          kind: 'agent',
          data: agent,
          sortKey: agent.startTime,
        });
      }
    });

    // Teams
    Array.from(teams.entries()).forEach(([teamId, team]) => {
      const members = team.memberIds
        .map((id: string) => trackedAgents.get(id))
        .filter((a: TrackedAgent | undefined): a is TrackedAgent => a != null);

      if (members.length > 0) {
        const earliest = Math.min(...members.map((m: TrackedAgent) => m.startTime));
        entries.push({
          kind: 'team',
          data: {
            teamId,
            members,
            status: team.status,
            durationMs: team.durationMs,
          },
          sortKey: earliest,
        });
      }
    });

    // File changes grouped by agent
    if (fileChanges && fileChanges.length > 0) {
      const groups = new Map<string, FileChangeGroup>();
      for (const fc of fileChanges) {
        const key = fc.agentId;
        if (!groups.has(key)) {
          groups.set(key, {
            agentId: fc.agentId,
            agentRole: fc.agentRole,
            changes: [],
            timestamp: new Date(fc.timestamp).getTime(),
          });
        }
        const group = groups.get(key)!;
        group.changes.push(fc);
        group.timestamp = Math.max(group.timestamp, new Date(fc.timestamp).getTime());
      }
      for (const group of Array.from(groups.values())) {
        entries.push({
          kind: 'file_changes',
          data: group,
          // File summaries belong to their agent, not the latest file event.
          // Live and restored events use different clocks and arrival orders.
          sortKey: trackedAgents.get(group.agentId)?.startTime ?? group.timestamp,
        });
      }
    }

    for (const change of selfChanges ?? []) {
      entries.push({ kind: 'self_change', data: change, sortKey: new Date(change.createdAt).getTime() });
    }

    entries.sort(compareTimelineEntries);
    // Work from before the oldest loaded message comes with the messages around it.
    const start = older ? entries.findIndex(entry => entry.kind === 'message') : 0;
    return start > 0 ? entries.slice(start) : entries;
  }, [messages, trackedAgents, teams, fileChanges, selfChanges, older]);

  // Keep the viewport pinned while history, agents, streaming text and media
  // settle. User scrolling up stops following until they return to the bottom.
  const scrollToBottom = useCallback(() => {
    const el = scrollRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, []);

  const restorePosition = useCallback(() => {
    const el = scrollRef.current;
    if (!el?.clientHeight) return;
    const saved = pending.current;
    const grew = shownFirstId.current !== firstId;
    shownFirstId.current = firstId;
    if (saved) {
      if (saved.anchor && scrollToAnchor(el, saved.anchor)) {
        if (historyReady) pending.current = null;
      } else if (saved.anchor ? historyReady && (!older || older === 'failed') : historyReady || el.scrollHeight - el.clientHeight >= saved.top) {
        el.scrollTop = saved.top;
        pending.current = null;
      }
      // Otherwise the message is on an older page: the transcript waits at the top, which loads it.
    } else if (isNearBottomRef.current) {
      scrollToBottom();
    } else if (grew && anchorRef.current) {
      scrollToAnchor(el, anchorRef.current);
    }
  }, [historyReady, older, firstId, scrollToBottom]);

  useLayoutEffect(restorePosition, [timeline, streamingText, isLoading, restorePosition]);

  useEffect(() => {
    const observer = new ResizeObserver(() => {
      restorePosition();
    });
    if (contentRef.current) observer.observe(contentRef.current);
    if (scrollRef.current) observer.observe(scrollRef.current);
    return () => observer.disconnect();
  }, [restorePosition]);

  // Reaching the top loads the page before it. The observer starts again for
  // each page, so a page too short to scroll is followed by the next one.
  useEffect(() => {
    if (older !== 'more' || !onLoadOlder || !olderRef.current) return;
    const observer = new IntersectionObserver(seen => {
      if (seen.some(entry => entry.isIntersecting)) onLoadOlder();
    }, { root: scrollRef.current, rootMargin: '300px 0px 0px' });
    observer.observe(olderRef.current);
    return () => observer.disconnect();
  }, [older, onLoadOlder, firstId]);

  const handleScroll = useCallback(() => {
    const el = scrollRef.current;
    if (!el?.clientHeight || pending.current) return;
    const distanceFromBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    const nearBottom = distanceFromBottom < 120;
    isNearBottomRef.current = nearBottom;
    anchorRef.current = nearBottom ? undefined : anchorAt(el);
    if (sessionId) transcriptPositions?.set(sessionId, { top: el.scrollTop, following: nearBottom, anchor: anchorRef.current });
    setShowScrollBtn(!nearBottom);
  }, [sessionId, transcriptPositions]);

  function jumpToLatest() {
    const el = scrollRef.current;
    if (!el?.clientHeight) return;
    pending.current = null;
    isNearBottomRef.current = true;
    scrollToBottom();
    if (sessionId) transcriptPositions?.set(sessionId, { top: el.scrollTop, following: true });
    setShowScrollBtn(false);
  }

  const transcript = (
    <div ref={contentRef} className={cn("space-y-1", separateActivity && "session-reading-column")}>
      {avatarMotionPaused === undefined && <div className="flex justify-end">
        <button type="button" className="text-[11px] text-on-surface-variant hover:text-on-surface rounded px-2 py-1 motion-reduce:hidden"
          aria-pressed={motionPaused} onClick={() => setMotionPaused((paused) => !paused)}>
          {motionPaused ? 'Resume companion motion' : 'Pause companion motion'}
        </button>
      </div>}
      {/* Empty state */}
      {messages.length === 0 && !isLoading && !waitingForInput && !listening && !companionActivity && !backgroundWorkRunning && (
        <div className="flex flex-col items-center justify-center h-full text-on-surface-variant gap-3">
          <CompanionAvatar own={ownCompanion} appearance={companionAppearance} size={64} state={connected ? 'idle' : 'interrupted'} animated={connected && !motionPaused} />
          <span className="text-sm font-medium">{companionName}</span>
          <p className="text-sm">{emptyLabel}</p>
        </div>
      )}

      {older && (
        <div ref={olderRef} role="status" className="flex justify-center py-2 text-xs text-on-surface-variant">
          {older === 'loading' ? 'Loading older messages…' : (
            <button type="button" className="rounded px-2 py-1 underline hover:text-on-surface" onClick={onLoadOlder}>
              {older === 'failed' ? 'Older messages could not be loaded. Try again' : 'Load older messages'}
            </button>
          )}
        </div>
      )}

      {/* Timeline entries */}
      {timeline.map((entry, idx) => {
        if (separateActivity && (entry.kind === 'agent' || entry.kind === 'team' || (entry.kind === 'message' && (entry.data.role === 'narration' || entry.data.activityOnly)))) return null;
        switch (entry.kind) {
          case 'message':
            return <div key={`msg-${entry.data.id}`} data-message-id={entry.data.id} tabIndex={-1} className={entry.data.id === linkedMessageId ? 'rounded-lg outline-2 outline-offset-2 outline-primary/60' : undefined}><MemoMessageBubble message={entry.data} retry={!isLoading && !backgroundWorkRunning && retry?.under === entry.data.id ? retry.question : undefined} sessionId={sessionId} untrusted={untrusted} onOpenFile={onOpenFile} onResend={onResend} onRetry={onRetry} onBranch={onBranch} onStopAndSend={onStopAndSend} companionName={companionName} companionAppearance={companionAppearance} ownCompanion={ownCompanion} motionPaused={motionPaused} /></div>;
          case 'agent':
            return <MemoAgentActivityInline key={`agent-${entry.data.id}`} agent={entry.data} onOpenFile={onOpenFile} />;
          case 'team':
            return (
              <MemoTeamActivityInline
                key={`team-${entry.data.teamId}`}
                teamId={entry.data.teamId}
                members={entry.data.members}
                status={entry.data.status}
                durationMs={entry.data.durationMs}
                onOpenFile={onOpenFile}
              />
            );
          case 'file_changes':
            return <MemoFileChangesInline key={`files-${entry.data.agentId}`} group={entry.data} />;
          case 'self_change':
            return sessionId ? <SelfChangeLine key={`change-${entry.data.id}`} change={entry.data} sessionId={sessionId} /> : null;
        }
      })}

      {/* One live companion; older transcript avatars remain still. */}
      {streamingText ? (
        <AssistantMessageFrame name={companionActivity?.name ?? companionName}
          appearance={companionActivity ? companionActivity.appearance : companionAppearance}
          own={companionActivity ? companionActivity.own : ownCompanion}
          state={!connected ? 'interrupted' : companionActivity?.state ?? (waitingForInput ? 'waiting' : 'working')}
          animated={connected && !motionPaused} streaming>
          {!separateActivity && (!connected || waitingForInput) && <p role="status" className="text-sm text-on-surface-variant">
            {!connected ? 'Connection lost — activity may be out of date.' : 'Waiting for your input'}
          </p>}
          <div className={assistantBubbleClass} data-testid="assistant-message-body">
            <StreamingContent text={streamingText} untrusted={untrusted} onOpenFile={onOpenFile} />
          </div>
        </AssistantMessageFrame>
      ) : !separateActivity && (messages.length > 0 || isLoading || waitingForInput || listening || companionActivity || backgroundWorkRunning) && (
        <div className="flex items-start gap-3 py-3" data-testid="companion-activity">
          <CompanionAvatar own={companionActivity ? companionActivity.own : ownCompanion} appearance={companionActivity ? companionActivity.appearance : companionAppearance} state={!connected ? 'interrupted' : companionActivity?.state ?? (waitingForInput ? 'waiting' : isLoading || backgroundWorkRunning ? 'working' : listening ? 'listening' : 'idle')} animated={connected && !motionPaused} />
          <div className="min-w-0 flex-1">
            <p className="text-[11px] text-on-surface-variant mb-1">{companionActivity?.name ?? companionName}</p>
            {(!connected || waitingForInput) && <p role="status" className="text-sm text-on-surface-variant mb-1">
              {!connected ? 'Connection lost — activity may be out of date.' : 'Waiting for your input'}
            </p>}
            <span className="text-sm text-accent">
              {!connected ? 'Reconnecting…' : companionActivity ? companionActivity.label : waitingForInput ? 'Review the pending request below.' : isLoading ? (statusMessage || 'Thinking...') : backgroundWorkRunning ? 'We’re still working. You can send a message anytime.' : listening ? 'Listening…' : 'Ready for your next idea.'}
            </span>
          </div>
        </div>
      )}
    </div>
  );

  return (
    <div className="relative flex min-h-0 flex-1 flex-col">
      <div
        ref={scrollRef}
        data-testid="chat-timeline"
        onScroll={handleScroll}
        onWheel={() => { pending.current = null; }}
        onPointerDown={() => { pending.current = null; }}
        className="relative min-h-0 flex-1 overflow-y-auto overscroll-y-contain px-4 py-4"
      >
        <MarkdownFileSession.Provider value={sessionId}>{transcript}</MarkdownFileSession.Provider>
      </div>

      {/* Keep the button outside the scroll range so showing it leaves the latest message in place. */}
      {showScrollBtn && (
        <button
          type="button"
          onClick={jumpToLatest}
          className="absolute bottom-4 left-1/2 z-10 flex -translate-x-1/2 items-center gap-1.5 rounded-full border border-outline-variant/10 bg-surface-container/90 px-3 py-1.5 text-xs text-on-surface-variant shadow-lg backdrop-blur-xs transition-colors hover:text-on-surface"
        >
          <ChevronDown className="h-3.5 w-3.5" aria-hidden />
          Scroll to bottom
        </button>
      )}
    </div>
  );
}
