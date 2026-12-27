'use client';

import type { LaneState } from '../../../../src/shared/pipeline-lanes';
import { useQuery } from '@tanstack/react-query';
import {
  ArrowLeft, Loader2, Pause, Play, Square, Trash2,
} from 'lucide-react';
import Link from 'next/link';
import { useRouter, useSearchParams } from 'next/navigation';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { useDesktopPanes } from '@/components/desktop/panes';
import { AgentTimeline } from '@/components/agent-timeline';
import { PageHeader } from '@/components/ui/page-header';
import { StatusBadge, type StatusVariant } from '@/components/ui/status-badge';
import { type PipelineBudget, PipelineView } from '@/components/pipeline-view';
import { PipelinePermissions } from '@/components/pipeline-permissions';
import type { PipelinePermissionProfile } from '../../../../src/shared/pipeline-permissions';
import { VerificationEvidence } from '@/components/verification-evidence';
import { useAgentEvents } from '@/hooks/useAgentEvents';
import { api } from '@/lib/api';
import { agentCompletionLabel, type AgentCompletionReason } from '../../../../src/shared/agent-completion';
import { useWorkspaceId } from '@/lib/workspace-context';
import { RunInsight } from './run-insight';

interface AgentDetail {
  id: string;
  sessionId: string;
  userId: string;
  topic: string;
  model: string;
  status: string;
  completionReason?: AgentCompletionReason;
  iteration: number;
  createdAt: string;
  metadata: Record<string, unknown>;
}

interface PipelineDetail {
  pipeline: {
    id: string;
    title: string;
    type: string;
    status: string;
    currentNodeKey: string | null;
    maxParallelItems?: number;
    metadata?: { permissionProfile?: { profile?: Partial<PipelinePermissionProfile> } };
  };
  budget?: PipelineBudget;
  nodes: Array<{
    id: string;
    nodeKey: string;
    name: string;
    role: string;
    status: string;
    kind?: 'step' | 'foreach' | 'human';
    ordinal: number;
    parentNodeKey?: string | null;
    output?: string;
    error?: string;
  }>;
  plan?: Array<{
    id: string;
    ordinal: number;
    title: string;
    detail?: string | null;
    status: 'pending' | 'running' | 'done' | 'failed' | 'skipped';
    lane?: LaneState | null;
    parallel?: 'auto' | 'serial';
    dependsOn?: string[];
  }>;
}

export default function AgentDetailPage() {
  const workspaceId = useWorkspaceId();
  const panes = useDesktopPanes();
  const router = useRouter();
  const agentId = useSearchParams().get('id') ?? '';

  // Detail is an archive view. Ask for durable DB ids even while a completed
  // worker remains in memory with only the last 200 events in its live ring.
  const { events } = useAgentEvents(agentId, 'persisted');

  // Fetch agent details
  const { data: agent, isLoading } = useQuery({
    queryKey: ['agent', agentId, workspaceId],
    queryFn: async () => {
      try {
        return await api.get<AgentDetail>(`/agents/${encodeURIComponent(agentId)}`);
      } catch {
        return null;
      }
    },
    enabled: !!agentId,
    refetchInterval: 5000,
  });

  // Fetch pipeline if this agent is a root agent for one
  const { data: pipelineData, refetch: refreshPipeline } = useQuery({
    queryKey: ['agent-pipeline', agentId, workspaceId],
    queryFn: async () => {
      try {
        // Asked for by its agent: the plain list holds only the runs of the
        // current workspace, and the agent may belong to another one.
        const { pipelines } = await api.get<{ pipelines: Array<{ id: string }> }>(
          `/pipelines?rootAgentId=${encodeURIComponent(agentId)}`,
        );
        const match = pipelines[0];
        if (match) {
          return api.get<PipelineDetail>(`/pipelines/${match.id}`);
        }
      } catch {
        // No pipeline
      }
      return null;
    },
    enabled: !!agentId,
    refetchInterval: 5000,
  });

  // Pause is cooperative: the walker stops at its next node boundary, where it
  // has just written a checkpoint. Resume walks on from that checkpoint.
  const handlePause = async (pipelineId: string) => {
    try {
      await api.post(`/pipelines/${pipelineId}/pause`);
    } catch (error) {
      console.error('Failed to pause pipeline:', error);
    }
  };

  const handleResume = async (pipelineId: string) => {
    try {
      await api.post(`/pipelines/${pipelineId}/resume`, {});
    } catch (error) {
      // The route answers 404/409 for a stale click (checkpoint gone, walker
      // still live); surfacing it beats a silent no-op.
      console.error('Failed to resume pipeline:', error);
      window.alert(`Could not resume: ${(error as Error).message}`);
    }
  };

  const handleStop = async () => {
    try {
      await api.post(`/agents/${agentId}/stop`);
    } catch (error) {
      console.error('Failed to stop agent:', error);
    }
  };

  const handleRemove = async () => {
    try {
      await api.delete(`/agents/${agentId}`);
      router.push('/agents');
    } catch (error) {
      console.error('Failed to remove agent:', error);
    }
  };

  if (isLoading) {
    return (
      <div className="flex items-center justify-center h-64">
        <Loader2 className="w-6 h-6 animate-spin text-on-surface-variant" />
      </div>
    );
  }

  if (!agent) {
    return (
      <div className="space-y-4">
        <button
          onClick={() => router.push('/agents')}
          className="flex items-center gap-2 text-sm text-on-surface-variant hover:text-on-surface"
        >
          <ArrowLeft className="w-4 h-4" />
          Back to Agents
        </button>
        <div className="text-center py-12 font-mono">
          <span aria-hidden className="block text-lg text-outline mb-2">?</span>
          <span className="text-[12px] text-on-surface-variant">agent not found</span>
        </div>
      </div>
    );
  }

  const traceHref = `/runs/view?id=${encodeURIComponent(agent.sessionId)}`;
  const isRunning = agent.status === 'running';
  const completionLabel = agent.status === 'completed'
    ? agentCompletionLabel(agent.completionReason)
    : undefined;
  const completedToolCalls = events.filter((event) => {
    if (event.type !== 'action' || !event.data || typeof event.data !== 'object') return false;
    return (event.data as { type?: string }).type === 'tool_call_complete';
  }).length;

  return (
    <div className="space-y-6">
      <PageHeader title="Agent details" description={agent.topic || undefined}
        badge={<StatusBadge variant={(isRunning ? 'success' : agent.status === 'completed' ? 'info'
          : agent.status === 'failed' ? 'danger' : 'neutral') satisfies StatusVariant} dot pulse={isRunning}>
          {agent.status}
        </StatusBadge>}
        actions={isRunning ? <button type="button" onClick={handleStop}
          className="inline-flex items-center gap-2 rounded-full border border-error/50 px-3 py-2 text-sm text-error hover:bg-error/10">
          <Square className="size-4" aria-hidden />Stop
        </button> : <button type="button" onClick={handleRemove}
          className="inline-flex items-center gap-2 rounded-full px-3 py-2 text-sm text-error hover:bg-error/10">
          <Trash2 className="size-4" aria-hidden />Remove
        </button>}
      />
      <ul className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-on-surface-variant wrap-anywhere">
        <li>Model <span className="text-on-surface">{agent.model}</span></li>
        <li>Started <time className="text-on-surface" dateTime={agent.createdAt}>{new Date(agent.createdAt).toLocaleString()}</time></li>
        <li>{agent.iteration} model turns</li>
        <li>{completedToolCalls} completed tool calls</li>
      </ul>
      {completionLabel && <p className="text-sm text-warning" role="status">{completionLabel}</p>}

      <div className="flex flex-wrap items-center gap-2">
        <DesktopPageNav label="Agent inspection" links={[
          { label: 'Mission control', href: '/agents' },
          { label: 'Run history', href: '/agents/history' },
          { label: 'Run trace', href: traceHref },
        ]} />
        {panes?.canOpen(traceHref) && <button type="button" className="px-3 py-2 text-sm text-primary underline" onClick={() => panes.open(traceHref)}>Open trace beside</button>}
      </div>

      <RunInsight agentId={agentId} />

      {/* Pipeline stepper (if applicable) */}
      {pipelineData?.pipeline && pipelineData.nodes && (
        <div className="bg-surface-container rounded-xl border border-outline-variant/60 p-4">
          <h2 className="section-label mb-3">
            pipeline: {pipelineData.pipeline.title}
            <span className="ml-2 normal-case tracking-normal">({pipelineData.pipeline.type})</span>
          </h2>
          <PipelineView
            nodes={pipelineData.nodes.map(n => ({
              id: n.id,
              nodeKey: n.nodeKey,
              name: n.name,
              role: n.role,
              status: n.status as any,
              kind: n.kind,
              ordinal: n.ordinal,
              parentNodeKey: n.parentNodeKey,
            }))}
            currentNodeKey={pipelineData.pipeline.currentNodeKey}
            plan={pipelineData.plan}
            pipelineId={pipelineData.pipeline.id}
            maxParallelItems={pipelineData.pipeline.maxParallelItems}
            budget={pipelineData.budget}
            onChanged={() => { void refreshPipeline(); }}
          />
          <div className="mt-3 flex flex-wrap items-center gap-3 text-sm">
            {pipelineData.pipeline.status === 'running' && (
              <button
                onClick={() => handlePause(pipelineData.pipeline.id)}
                className="flex items-center gap-2 px-3 py-1.5 rounded-full hover:bg-surface-variant/40 cursor-pointer"
              >
                <Pause className="w-4 h-4" />
                Pause
              </button>
            )}
            {/* Paused and explicitly stopped runs resume. A completed or failed one would
                re-run its last node against a paid model on a stray click. */}
            {['paused', 'stopped'].includes(pipelineData.pipeline.status) && (
              <button
                onClick={() => handleResume(pipelineData.pipeline.id)}
                className="flex items-center gap-2 px-3 py-1.5 rounded-full hover:bg-surface-variant/40 cursor-pointer"
              >
                <Play className="w-4 h-4" />
                Resume
              </button>
            )}
            <Link className="text-primary underline" href={`/pipelines?pipeline=${encodeURIComponent(pipelineData.pipeline.id)}`}>Pipeline run</Link>
          </div>
        </div>
      )}

      {pipelineData?.pipeline && <PipelinePermissions key={pipelineData.pipeline.id} id={pipelineData.pipeline.id} status={pipelineData.pipeline.status}
        stored={pipelineData.pipeline.metadata?.permissionProfile} onSaved={() => { void refreshPipeline(); }} />}

      {/* Verification evidence — self-hides when the session ran no checks. */}
      <VerificationEvidence sessionId={agent.sessionId} />

      {/* Event Timeline */}
      <div className="bg-surface-container rounded-xl border border-outline-variant/60">
        <div className="px-4 py-3 border-b border-outline-variant/10">
          <h2 className="text-sm font-semibold">
            Event timeline
            <span className="ml-2 normal-case tracking-normal font-normal">
              {events.length} recorded events
            </span>
          </h2>
          <p className="mt-1 text-[11px] text-on-surface-variant">
            Model turns are inference cycles reported by the agent. Recorded events also include
            status changes, thoughts, permissions, tool calls, tool results, and completion.
          </p>
        </div>
        <AgentTimeline events={events} className="p-4 max-h-[600px]" />
      </div>
    </div>
  );
}
