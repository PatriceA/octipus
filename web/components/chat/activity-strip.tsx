import './activity-strip.css';
import { memo, useState } from 'react';
import { Activity, BellRing, Check, ChevronDown, CircleAlert, Clock, Square } from 'lucide-react';
import { WorkspaceLink } from '@/components/desktop/session-link';
import { monitorSummary, useSessionMonitors } from './use-session-monitors';
import { agentCompletionLabel } from '../../../src/shared/agent-completion';
import { ElapsedTimer, formatDuration, ToolCallRow, type ChatMessageData, type TrackedAgent } from './message-timeline';

export interface ActivityRequest {
  sessionId?: string;
  input: boolean;
}

export interface SessionActivity {
  status?: 'queued' | 'working' | 'failed' | 'stopped';
  detail?: string;
  turnId?: string;
  ahead?: number;
  waits?: Readonly<Record<string, string>>;
}

interface StripProps {
  sessionId: string;
  connected: boolean;
  loading: boolean;
  statusMessage?: string | null;
  listening: boolean;
  activity?: SessionActivity;
  agents: ReadonlyMap<string, TrackedAgent>;
  requests: readonly ActivityRequest[];
  onReview: () => void;
  onShowActivity: () => void;
  watchMonitors: boolean;
  onShowMonitors: (button: HTMLButtonElement) => void;
}

const agentName = (agent: TrackedAgent) => agent.root ? 'Coordinator' : agent.role;
const agentStatus = { running: 'Working', completed: 'Completed', failed: 'Failed', stopped: 'Stopped' } as const;
const sessionStatus = { queued: 'Queued', working: 'Working', failed: 'Failed', stopped: 'Stopped' } as const;
const activityIcon = { running: Activity, completed: Check, failed: CircleAlert, stopped: Square };
const started = new Intl.DateTimeFormat(undefined, { month: 'short', day: 'numeric', hour: 'numeric', minute: '2-digit' });
const disclosureSummary = 'flex min-h-11 cursor-pointer list-none items-center gap-2 rounded-xl px-2 py-2.5 hover:bg-surface-container-low focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary [&::-webkit-details-marker]:hidden';

export const ChatActivityStrip = memo(function ChatActivityStrip({
  sessionId, connected, loading, statusMessage, listening, activity, agents, requests, onReview, onShowActivity, watchMonitors, onShowMonitors,
}: StripProps) {
  const [paused, setPaused] = useState(false);
  const monitors = useSessionMonitors(sessionId, { enabled: watchMonitors, running: loading });
  const wake = monitorSummary(monitors.data ?? [], monitors.isError, monitors.dataUpdatedAt);
  const request = requests.find(item => item.sessionId === sessionId);
  const remoteRequests = new Set(requests.flatMap(item => item.sessionId && item.sessionId !== sessionId ? [item.sessionId] : []));
  const working = [...agents.values()].filter(agent => agent.status === 'running');
  const currentWait = Object.values(activity?.waits ?? {})[0];
  const phase = activity?.status;
  const status = !connected ? 'Reconnecting'
    : request ? request.input ? 'Waiting for your input' : 'Waiting for approval'
      : currentWait ?? (phase === 'queued' ? 'Queued'
        : phase === 'failed' ? 'Failed' : phase === 'stopped' ? 'Stopped'
          : phase === 'working' || loading || working.length ? 'Working' : listening ? 'Listening' : null);

  const announcement = <span className="sr-only" aria-live="polite" aria-atomic="true">{wake?.label}</span>;
  if (!status && !remoteRequests.size && !wake) return <>{announcement}</>;
  const names = [...new Set(working.map(agentName))];
  const shownNames = names.slice(0, 3).join(', ');

  const running = status === 'Working' && !currentWait;
  const tool = working.map(agent => agent.toolCalls.at(-1)).find(call => call?.title && !call.status);
  const step = running && (tool?.title || statusMessage);
  const Icon = request ? BellRing : phase === 'failed' ? CircleAlert : phase === 'stopped' ? Square : Activity;

  return <>{announcement}<section aria-label="Chat activity" data-running={running || undefined}
    className="chat-activity-strip @[54rem]/chat:order-1 @[54rem]/chat:pr-20 flex shrink-0 flex-wrap items-center gap-x-3 border-y border-outline-variant/30 px-4 py-1 text-xs">
    {status && <div className={`flex min-w-0 items-center gap-2.5 text-on-surface-variant ${running ? 'flex-1' : ''}`}>
      {running ? <button type="button" className="chat-work-signal" data-paused={paused || undefined}
        onClick={() => setPaused(!paused)} aria-label={paused ? 'Resume work animation' : 'Pause work animation'}
        title={paused ? 'Resume work animation' : 'Pause work animation'}>
        <span /><span /><span /><span /><span />
      </button> : <Icon size={16} aria-hidden className="shrink-0 text-primary" />}
      <div className="min-w-0">
        <span role="status" className={running ? 'block truncate text-sm font-semibold text-on-surface' : 'break-words'}>
          {status}{shownNames && ` · ${shownNames}${names.length > 3 ? ` +${names.length - 3}` : ''}`}
        </span>
        {step && <p className="truncate text-sm" title={step}>{step}</p>}
      </div>
    </div>}
    {status && connected && <button type="button" className="min-h-8 shrink-0 text-primary hover:underline" onClick={onShowActivity}>View activity</button>}
    {request && <button type="button" className="min-h-8 shrink-0 font-medium text-primary underline" onClick={onReview}>Review request</button>}
    {wake && <button type="button" aria-haspopup="dialog" title="Open session monitors"
      className="inline-flex min-h-8 min-w-0 items-center gap-1.5 rounded-lg py-1 text-left text-primary hover:underline"
      onClick={event => onShowMonitors(event.currentTarget)}>
      <BellRing size={14} aria-hidden className="shrink-0" />
      <span className="flex flex-wrap gap-x-2">
        <span className="font-medium">{wake.label}</span>
        {wake.detail && <span className="text-on-surface-variant">{wake.detail}</span>}
      </span>
    </button>}
    {remoteRequests.size === 1 && <WorkspaceLink className="inline-flex min-h-8 shrink-0 items-center text-primary underline" href={`/chat?session=${encodeURIComponent([...remoteRequests][0])}`}>Open request session</WorkspaceLink>}
    {remoteRequests.size > 1 && (
      <details className="min-h-8 shrink-0">
        <summary className="cursor-pointer py-2 text-primary underline">{remoteRequests.size} sessions need a response</summary>
        <ul className="space-y-2 pb-2">
          {[...remoteRequests].map((id, index) => <li key={id}><WorkspaceLink className="text-primary underline" href={`/chat?session=${encodeURIComponent(id)}`}>Open request session {index + 1}</WorkspaceLink></li>)}
        </ul>
      </details>
    )}
  </section></>;
});

export function ChatActivityDetails({ activity, statusMessage, updates, agents, onOpenFile }: {
  activity?: SessionActivity;
  statusMessage: string | null;
  updates: readonly Pick<ChatMessageData, 'id' | 'content'>[];
  agents: ReadonlyMap<string, TrackedAgent>;
  onOpenFile: (path: string) => void;
}) {
  const [visibleCount, setVisibleCount] = useState(30);
  const recent = [...agents.values()].sort((a, b) => Number(b.status === 'running') - Number(a.status === 'running') || b.startTime - a.startTime);
  const title = activity?.status && sessionStatus[activity.status];
  const detail = activity?.detail || statusMessage;
  const extraDetail = detail && !updates.some(update => update.content === detail) ? detail : null;

  return <section aria-label="Agent activity" className="space-y-2 text-sm">
    {!recent.length && !updates.length && !detail && !title && <p className="px-1 text-on-surface-variant">No recorded agent activity for this conversation.</p>}
    {!recent.length && !updates.length && !detail && title && <p className="px-1 text-on-surface-variant">{title}</p>}
    {(updates.length > 0 || extraDetail) && <details className="group/activity rounded-xl bg-surface-container-low">
      <summary className={disclosureSummary}>
        <span className="min-w-0 flex-1 font-medium">Session updates</span>
        {title && <span className="text-xs text-on-surface-variant">{title}</span>}
        <DisclosureIcon />
      </summary>
      <ul aria-label="Session updates" className="max-h-52 space-y-3 overflow-y-auto border-t border-outline-variant p-3 text-xs text-on-surface-variant">
        {extraDetail && <li className="whitespace-pre-wrap [overflow-wrap:anywhere]">{extraDetail}</li>}
        {updates.map(update => <li key={update.id} className="whitespace-pre-wrap [overflow-wrap:anywhere]">{update.content}</li>)}
      </ul>
    </details>}
    <div>
      {recent.slice(0, visibleCount).map(agent => <AgentDetails key={agent.id} agent={agent} wait={activity?.waits?.[agent.id]} onOpenFile={onOpenFile} />)}
    </div>
    {recent.length > visibleCount && <button type="button" className="rounded-full bg-primary/10 px-4 py-2 text-xs text-primary"
      onClick={() => setVisibleCount(count => count + 30)}>Show more agents ({recent.length - visibleCount} remaining)</button>}
  </section>;
}

function DisclosureIcon() {
  return <ChevronDown size={16} aria-hidden className="shrink-0 text-on-surface-variant group-open/activity:rotate-180" />;
}

function AgentDetails({ agent, wait, onOpenFile }: { agent: TrackedAgent; wait?: string; onOpenFile: (path: string) => void }) {
  const [expanded, setExpanded] = useState(false);
  const working = agent.status === 'running';
  const Icon = working && wait ? Clock : activityIcon[agent.status];
  const status = agentStatus[agent.status];
  const completionLabel = agent.status === 'completed' ? agentCompletionLabel(agent.completionReason) : undefined;
  const duration = agent.durationMs ?? (agent.endTime === undefined ? undefined : agent.endTime - agent.startTime);
  const hasMetadata = agent.model || agent.iterations != null || agent.totalTokens != null || agent.stageName || completionLabel || working && wait;
  return (
    <details className="group/activity relative before:absolute before:inset-y-0 before:left-[21px] before:w-px before:bg-outline-variant/70 first:before:top-6 last:before:h-6 only:before:hidden open:rounded-xl open:bg-surface-container-low" onToggle={event => setExpanded(event.currentTarget.open)}>
      <summary className={disclosureSummary}>
        <span className={`relative grid size-7 shrink-0 place-items-center rounded-full bg-surface-container ring-1 ring-outline-variant/60 ${working ? 'text-primary' : agent.status === 'failed' ? 'text-error' : 'text-on-surface-variant'}`}>
          <Icon size={15} aria-hidden />
        </span>
        <span className="min-w-0 flex-1">
          <span className="block truncate font-medium" title={agentName(agent)}>{agentName(agent)}</span>
          {Number.isFinite(agent.startTime) && <span className="block text-xs text-on-surface-variant">{started.format(agent.startTime)}</span>}
        </span>
        <span className={`shrink-0 text-xs ${agent.status === 'failed' ? 'text-error' : 'text-on-surface-variant'}`}>{working && wait ? 'Waiting' : status}</span>
        {working ? <ElapsedTimer startTime={agent.startTime} /> :
          duration !== undefined && duration > 0 && <span className="shrink-0 text-xs tabular-nums text-on-surface-variant">{formatDuration(duration)}</span>}
        <DisclosureIcon />
      </summary>
      {expanded && <div className="space-y-2 pb-3 pl-11 pr-3 text-xs">
        {hasMetadata && <div className="flex flex-wrap gap-x-3 gap-y-1 text-on-surface-variant [overflow-wrap:anywhere]">
          {agent.stageName && <span>{agent.stageName}</span>}
          {agent.model && <span>{agent.model}</span>}
          {agent.iterations != null && <span>{agent.iterations} model {agent.iterations === 1 ? 'turn' : 'turns'}</span>}
          {agent.totalTokens != null && <span>{agent.totalTokens.toLocaleString()} tokens</span>}
          {completionLabel && <span className="text-warning">{completionLabel}</span>}
        </div>}
        {working && wait && <p className="text-on-surface-variant [overflow-wrap:anywhere]">{wait}</p>}
        {agent.error && <p className="max-h-40 overflow-y-auto whitespace-pre-wrap text-error [overflow-wrap:anywhere]">{agent.error}</p>}
        {agent.toolCalls.length > 0 && <div>
          <p className="mb-1 text-on-surface-variant">{agent.toolCalls.length} tool {agent.toolCalls.length === 1 ? 'call' : 'calls'}</p>
          {agent.toolCalls.map(call => <ToolCallRow key={call.id} tc={call} onOpenFile={onOpenFile} terminal={!working} />)}
        </div>}
        {!hasMetadata && !agent.error && !agent.toolCalls.length && <p className="text-on-surface-variant">No details recorded for this agent.</p>}
      </div>}
    </details>
  );
}
