'use client';

import { useQuery } from '@tanstack/react-query';
import Link from 'next/link';
import type { ComponentProps } from 'react';
import { PipelineView } from '@/components/pipeline-view';
import { PageHeader } from '@/components/ui/page-header';
import { StatusBadge } from '@/components/ui/status-badge';
import { api } from '@/lib/api';
import { useWorkspaceId } from '@/lib/workspace-context';

type PipelineViewData = Pick<ComponentProps<typeof PipelineView>, 'nodes' | 'plan' | 'budget'>;

interface PipelineRunDetail extends PipelineViewData {
  pipeline: {
    title: string;
    status: string;
    summary: string | null;
    rootAgentId: string | null;
    sessionId: string | null;
    currentNodeKey: string | null;
  };
}

export function PipelineRun({ id }: { id: string }) {
  const workspaceId = useWorkspaceId();
  const run = useQuery({
    queryKey: ['pipeline-run', workspaceId, id],
    queryFn: () => api.get<PipelineRunDetail>(`/pipelines/${encodeURIComponent(id)}`),
    refetchInterval: query => ['running', 'awaiting_approval'].includes(query.state.data?.pipeline.status ?? '') ? 5000 : false,
  });
  const result = run.data;

  return <div className="space-y-4">
    <PageHeader title={result?.pipeline.title || 'Pipeline run'}
      badge={result && <StatusBadge>{result.pipeline.status.replaceAll('_', ' ')}</StatusBadge>}
      actions={<Link href="/pipelines" className="rounded-lg border border-outline-variant px-3 py-2 text-sm hover:bg-surface-container">Pipeline templates</Link>} />
    {run.isPending && <p role="status" className="text-sm text-on-surface-variant">Loading pipeline run…</p>}
    {run.isError && <p role="alert" className="text-sm text-warning">Could not load the pipeline run.{' '}
      <button type="button" className="underline" onClick={() => void run.refetch()}>Retry</button>
    </p>}
    {result && <>
      <div className="flex flex-wrap gap-3 text-sm text-primary">
        {result.pipeline.rootAgentId && <Link className="underline" href={`/agents/view?id=${encodeURIComponent(result.pipeline.rootAgentId)}`}>Agent details</Link>}
        {result.pipeline.sessionId && <Link className="underline" href={`/runs/view?id=${encodeURIComponent(result.pipeline.sessionId)}`}>Run trace</Link>}
      </div>
      {result.pipeline.summary && <p className="text-sm text-on-surface-variant whitespace-pre-wrap">{result.pipeline.summary}</p>}
      <PipelineView nodes={result.nodes} plan={result.plan} budget={result.budget} currentNodeKey={result.pipeline.currentNodeKey} />
    </>}
  </div>;
}
