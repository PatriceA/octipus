import { memo, useState, type ReactNode } from 'react';
import { Activity } from 'lucide-react';
import Link from 'next/link';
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
  listening: boolean;
  activity?: SessionActivity;
  agents: ReadonlyMap<string, TrackedAgent>;
  requests: readonly ActivityRequest[];
  onReview: () => void;
  onShowActivity: () => void;
}

const agentName = (agent: TrackedAgent) => agent.root ? 'Coordinator' : agent.role;
const agentStatus = { running: 'Working', completed: 'Completed', failed: 'Failed', stopped: 'Stopped' } as const;

export const ChatActivityStrip = memo(function ChatActivityStrip({
  sessionId, connected, loading, listening, activity, agents, requests, onReview, onShowActivity,
}: StripProps) {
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

  if (!status && !remoteRequests.size) return null;
  const names = [...new Set(working.map(agentName))];
  const shownNames = names.slice(0, 3).join(', ');

  return <section aria-label="Chat activity" className="@[54rem]/chat:order-1 @[54rem]/chat:pr-20 flex shrink-0 flex-wrap items-center gap-x-3 border-y border-outline-variant/30 px-4 py-1 text-xs">
    {status && <span role="status" className="inline-flex min-w-0 items-center gap-1.5 text-on-surface-variant">
      <Activity size={14} aria-hidden className="shrink-0 text-primary" />
      <span>{status}{shownNames && ` · ${shownNames}${names.length > 3 ? ` +${names.length - 3}` : ''}`}</span>
    </span>}
    {status && connected && <button type="button" className="min-h-8 shrink-0 text-primary hover:underline" onClick={onShowActivity}>View activity</button>}
    {request && <button type="button" className="min-h-8 shrink-0 font-medium text-primary underline" onClick={onReview}>Review request</button>}
    {remoteRequests.size === 1 && <Link className="inline-flex min-h-8 shrink-0 items-center text-primary underline" href={`/chat?session=${encodeURIComponent([...remoteRequests][0])}`}>Open request session</Link>}
    {remoteRequests.size > 1 && (
      <details className="min-h-8 shrink-0">
        <summary className="cursor-pointer py-2 text-primary underline">{remoteRequests.size} sessions need a response</summary>
        <ul className="space-y-2 pb-2">
          {[...remoteRequests].map((id, index) => <li key={id}><Link className="text-primary underline" href={`/chat?session=${encodeURIComponent(id)}`}>Open request session {index + 1}</Link></li>)}
        </ul>
      </details>
    )}
  </section>;
});

export function ChatActivityDetails({ activity, statusMessage, updates, agents, onOpenFile }: {
  activity?: SessionActivity;
  statusMessage?: string | null;
  updates: readonly Pick<ChatMessageData, 'id' | 'content'>[];
  agents: ReadonlyMap<string, TrackedAgent>;
  onOpenFile: (path: string) => void;
}) {
  const recent = [...agents.values()].sort((a, b) => b.startTime - a.startTime);
  const detail = activity?.detail ?? statusMessage;

  return <section aria-label="Agent activity" className="space-y-2 p-2 text-xs">
    {!recent.length && !updates.length && !detail && <p className="text-on-surface-variant">No recorded agent activity for this conversation.</p>}
    {detail && <p className="break-words text-on-surface-variant">{detail}</p>}
    {updates.length > 0 && <ul aria-label="Session updates" className="space-y-1">
      {updates.map(update => <li key={update.id} className="whitespace-pre-wrap break-words text-on-surface-variant">{update.content}</li>)}
    </ul>}
    {recent.map(agent => <AgentDetails key={agent.id} agent={agent} wait={activity?.waits?.[agent.id]} onOpenFile={onOpenFile} />)}
  </section>;
}

function AgentDetails({ agent, wait, onOpenFile }: { agent: TrackedAgent; wait?: string; onOpenFile: (path: string) => void }) {
  const [expanded, setExpanded] = useState(false);
  const status = wait ?? agentStatus[agent.status];
  const completionLabel = agent.status === 'completed' ? agentCompletionLabel(agent.completionReason) : undefined;
  const duration = agent.durationMs ?? (agent.endTime === undefined ? undefined : agent.endTime - agent.startTime);
  const summary: ReactNode = <>
    <span className="font-medium">{agentName(agent)}</span>
    <span className="text-on-surface-variant">{status}</span>
    {agent.status === 'running' ? <ElapsedTimer startTime={agent.startTime} /> :
      duration !== undefined && <span className="tabular-nums text-on-surface-variant">{formatDuration(duration)}</span>}
  </>;
  return (
    <details className="rounded border border-outline-variant/30 px-2 py-1" onToggle={event => setExpanded(event.currentTarget.open)}>
      <summary className="flex min-h-7 cursor-pointer flex-wrap items-center gap-x-2 gap-y-1">
        {summary}
        {agent.model && <span className="text-on-surface-variant">{agent.model}</span>}
        {agent.iterations != null && <span className="text-on-surface-variant" title="Model inference cycles reported by this agent">{agent.iterations} model turns</span>}
        {completionLabel && <span className="text-warning">{completionLabel}</span>}
        {agent.toolCalls.length > 0 && <span className="text-on-surface-variant">{agent.toolCalls.length} tool {agent.toolCalls.length === 1 ? 'call' : 'calls'}</span>}
      </summary>
      {expanded && agent.error && <p className="break-words py-1 text-error">{agent.error}</p>}
      {expanded && agent.toolCalls.map(call => <ToolCallRow key={call.id} tc={call} onOpenFile={onOpenFile} terminal={agent.status !== 'running'} />)}
    </details>
  );
}
