import { memo, useMemo, useState, type ReactNode } from 'react';
import { Activity, ChevronRight } from 'lucide-react';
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

interface Props {
  sessionId: string;
  connected: boolean;
  loading: boolean;
  listening: boolean;
  statusMessage?: string | null;
  updates: readonly Pick<ChatMessageData, 'id' | 'content'>[];
  activity?: SessionActivity;
  agents: ReadonlyMap<string, TrackedAgent>;
  requests: readonly ActivityRequest[];
  onReview: () => void;
  onOpenFile: (path: string) => void;
}

const agentName = (agent: TrackedAgent) => agent.root ? 'Coordinator' : agent.role;
const agentStatus = { running: 'Working', completed: 'Completed', failed: 'Failed', stopped: 'Stopped' } as const;

export const ChatActivityStrip = memo(function ChatActivityStrip({
  sessionId, connected, loading, listening, statusMessage, updates, activity, agents, requests, onReview, onOpenFile,
}: Props) {
  const [expanded, setExpanded] = useState(false);
  const request = requests.find(item => item.sessionId === sessionId);
  const remoteRequests = new Set(requests.flatMap(item => item.sessionId && item.sessionId !== sessionId ? [item.sessionId] : []));
  const recent = useMemo(() => [...agents.values()].sort((a, b) => b.startTime - a.startTime), [agents]);
  const working = recent.filter(agent => agent.status === 'running');
  const currentWait = Object.values(activity?.waits ?? {})[0];
  const phase = activity?.status;
  const status = !connected ? 'Reconnecting'
    : request ? request.input ? 'Waiting for your input' : 'Waiting for approval'
      : currentWait ?? (phase === 'queued' ? 'Queued'
        : phase === 'failed' ? 'Failed' : phase === 'stopped' ? 'Stopped'
          : phase === 'working' || loading || working.length ? 'Working' : listening ? 'Listening' : 'Ready');
  const names = [...new Set(working.map(agentName))];
  const shownNames = names.slice(0, 3).join(', ');
  const detail = activity?.detail ?? statusMessage;
  const hasDetails = recent.length > 0 || updates.length > 0 || detail || currentWait;

  const label = <><Activity size={14} aria-hidden="true" className="shrink-0 text-primary" />
    <span className="font-medium">Agent activity</span>
    <span role="status" className="min-w-0 truncate text-on-surface-variant">
      <span>{status}</span>
      {shownNames && <span className="ml-1.5">· {shownNames}{names.length > 3 && ` +${names.length - 3}`}</span>}
    </span></>;

  return (
    <section aria-label="Chat activity" className="flex shrink-0 flex-wrap items-start gap-x-3 border-y border-outline-variant/30 bg-surface-container-low px-4 py-1 text-xs min-[1100px]:order-1">
      {hasDetails ? (
        <details className="group min-w-0 flex-1 basis-64" onToggle={event => setExpanded(event.currentTarget.open)}>
          <summary className="flex min-h-8 cursor-pointer list-none items-center gap-1.5">
            <ChevronRight className="group-open:rotate-90" size={13} aria-hidden="true" />
            {label}
          </summary>
          {expanded && <div className="max-h-[min(18rem,36dvh)] space-y-1.5 overflow-y-auto overscroll-contain pb-2">
            {detail && <p className="break-words text-on-surface-variant">{detail}</p>}
            {updates.length > 0 && <ul aria-label="Session updates" className="space-y-1">
              {updates.map(update => <li key={update.id} className="whitespace-pre-wrap break-words text-on-surface-variant">{update.content}</li>)}
            </ul>}
            {recent.map(agent => (
              <AgentDetails key={agent.id} agent={agent} wait={activity?.waits?.[agent.id]} onOpenFile={onOpenFile} />
            ))}
          </div>}
        </details>
      ) : <div className="flex min-h-8 min-w-0 flex-1 items-center gap-1.5">{label}</div>}
      {request && <button type="button" className="min-h-8 shrink-0 text-primary underline" onClick={onReview}>Review request</button>}
      {remoteRequests.size === 1 && <Link className="inline-flex min-h-8 shrink-0 items-center text-primary underline" href={`/chat?session=${encodeURIComponent([...remoteRequests][0])}`}>Open request session</Link>}
      {remoteRequests.size > 1 && (
        <details className="min-h-8 shrink-0">
          <summary className="cursor-pointer py-2 text-primary underline">{remoteRequests.size} sessions need a response</summary>
          <ul className="space-y-2 pb-2">
            {[...remoteRequests].map((id, index) => <li key={id}><Link className="text-primary underline" href={`/chat?session=${encodeURIComponent(id)}`}>Open request session {index + 1}</Link></li>)}
          </ul>
        </details>
      )}
    </section>
  );
});

function AgentDetails({ agent, wait, onOpenFile }: { agent: TrackedAgent; wait?: string; onOpenFile: (path: string) => void }) {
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
    <details className="rounded border border-outline-variant/30 px-2 py-1">
      <summary className="flex min-h-7 cursor-pointer flex-wrap items-center gap-x-2 gap-y-1">
        {summary}
        {agent.model && <span className="text-on-surface-variant">{agent.model}</span>}
        {agent.totalTokens != null && <span className="text-on-surface-variant">{agent.totalTokens} tokens</span>}
        {agent.iterations != null && <span className="text-on-surface-variant" title="Model inference cycles reported by this agent">{agent.iterations} model turns</span>}
        {completionLabel && <span className="text-warning">{completionLabel}</span>}
        {agent.toolCalls.length > 0 && <span className="text-on-surface-variant">{agent.toolCalls.length} tool {agent.toolCalls.length === 1 ? 'call' : 'calls'}</span>}
      </summary>
      {agent.error && <p className="break-words py-1 text-error">{agent.error}</p>}
      {agent.toolCalls.map(call => <ToolCallRow key={call.id} tc={call} onOpenFile={onOpenFile} terminal={agent.status !== 'running'} />)}
    </details>
  );
}
