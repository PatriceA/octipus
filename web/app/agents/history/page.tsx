'use client';

import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Bot, ChevronLeft, ChevronRight, Loader2, X } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useRef, useState } from 'react';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { PageHeader } from '@/components/ui/page-header';
import { Portal } from '@/components/ui/portal';
import { StatusBadge, type StatusVariant } from '@/components/ui/status-badge';
import { api } from '@/lib/api';
import { useWorkspaceId } from '@/lib/workspace-context';

interface Agent {
  id: string;
  sessionId: string;
  userId: string;
  status: 'idle' | 'running' | 'paused' | 'stopped' | 'completed' | 'failed';
  topic: string;
  model: string;
  role: string;
  createdAt: string;
  iteration: number;
}

function AgentStatusBadge({ status }: { status: Agent['status'] }) {
  const variants: Record<Agent['status'], StatusVariant> = {
    idle: 'neutral',
    running: 'success',
    paused: 'warning',
    stopped: 'neutral',
    completed: 'info',
    failed: 'danger',
  };
  return (
    <StatusBadge variant={variants[status] ?? 'neutral'} dot pulse={status === 'running'}>
      {status}
    </StatusBadge>
  );
}

interface NewAgentModalProps {
  open: boolean;
  submitting: boolean;
  error?: string;
  onClose: () => void;
  onSpawn: (message: string, model: string) => Promise<boolean>;
}

function NewAgentModal({ open, submitting, error, onClose, onSpawn }: NewAgentModalProps) {
  const panel = useRef<HTMLDialogElement>(null);
  const [task, setTask] = useState('');
  const [model, setModel] = useState('');

  useEffect(() => {
    if (open && panel.current && !panel.current.open) panel.current.showModal();
  }, [open]);

  if (!open) return null;

  const dismiss = () => {
    panel.current?.close();
    onClose();
  };
  const handleSubmit = async () => {
    if (!task.trim() || submitting) return;
    if (await onSpawn(task.trim(), model.trim())) {
      dismiss();
      setTask('');
      setModel('');
    }
  };

  return <Portal>
    <dialog ref={panel} aria-label="New Agent" onCancel={event => {
      event.preventDefault();
      dismiss();
    }} className="fixed inset-0 m-auto max-h-[85dvh] w-[calc(100%-1.5rem)] max-w-lg overflow-auto rounded-2xl border border-outline-variant bg-surface-container p-5 text-on-surface shadow-xl backdrop:bg-black/50">
      <div className="mb-4 flex items-center justify-between gap-2">
        <h2 className="text-lg font-semibold">New Agent</h2>
        <button type="button" aria-label="Close" onClick={dismiss} className="grid size-8 cursor-pointer place-items-center rounded-lg hover:bg-surface-container-high">
          <X className="size-4" aria-hidden />
        </button>
      </div>
      <form className="space-y-4" onSubmit={event => { event.preventDefault(); void handleSubmit(); }}>
        <label className="block space-y-1 text-sm">
          <span className="font-medium">Task description</span>
          <textarea value={task} onChange={event => setTask(event.target.value)} rows={4} disabled={submitting}
            className="w-full rounded-lg border border-outline-variant bg-surface-container-high px-3 py-2 focus:ring-2 focus:ring-primary"
            placeholder="Describe what Octipus should do…" />
        </label>
        <label className="block space-y-1 text-sm">
          <span className="font-medium">Model (optional)</span>
          <input value={model} onChange={event => setModel(event.target.value)} disabled={submitting}
            className="w-full rounded-lg border border-outline-variant bg-surface-container-high px-3 py-2 focus:ring-2 focus:ring-primary"
            placeholder="Use the default model" />
        </label>
        {error && <p role="alert" className="text-sm text-error">{error}</p>}
        <div className="flex flex-wrap justify-end gap-2 pt-2">
          <button type="button" onClick={dismiss} className="rounded-full px-4 py-2 text-sm text-on-surface-variant hover:bg-surface-container-high">{submitting ? 'Hide' : 'Cancel'}</button>
          <button type="submit" disabled={submitting || !task.trim()} className="inline-flex items-center gap-2 rounded-full bg-primary px-4 py-2 text-sm font-medium text-on-primary disabled:opacity-50">
            {submitting ? <Loader2 className="size-4 animate-spin" aria-hidden /> : <Bot className="size-4" aria-hidden />}
            Spawn Agent
          </button>
        </div>
      </form>
    </dialog>
  </Portal>;
}

const PAGE_SIZE = 50;

interface AgentsResponse {
  agents: Agent[];
  total: number;
  limit: number;
  offset: number;
  hasMore: boolean;
}

export default function AgentsPage() {
  const workspaceId = useWorkspaceId();
  const [showNewAgent, setShowNewAgent] = useState(false);
  const [offset, setOffset] = useState(0);

  const cache = useQueryClient();
  const { data, isLoading, isError, refetch } = useQuery({
    queryKey: ['agents', offset, workspaceId],
    queryFn: () => api.get<AgentsResponse>(`/agents?limit=${PAGE_SIZE}&offset=${offset}`),
    retry: false,
    // Live agents only change on the first page; history is static, so we
    // only poll page 0. Slower cadence (5s) than the old 2s to cut churn.
    // Keep the previous page visible while the next loads to avoid flicker.
    refetchInterval: offset === 0 ? 5000 : false,
    placeholderData: keepPreviousData,
  });

  const agents = data?.agents ?? [];
  const total = data?.total ?? 0;
  const hasMore = data?.hasMore ?? false;

  const spawnInFlight = useRef(false);
  const spawn = useMutation({
    mutationFn: ({ message, model }: { message: string; model: string }) =>
      api.post('/chat', { message, ...(model ? { model } : {}) }),
    onSuccess: () => { void cache.invalidateQueries({ queryKey: ['agents'], predicate: query => query.queryKey[2] === workspaceId }); },
  });
  const startAgent = async (message: string, model: string) => {
    if (spawnInFlight.current) return false;
    spawnInFlight.current = true;
    try {
      await spawn.mutateAsync({ message, model });
      return true;
    } catch {
      return false; // The mutation error is shown whether the dialog is open or closed.
    } finally {
      spawnInFlight.current = false;
    }
  };

  const action = useMutation({
    mutationFn: ({ id, stop }: { id: string; stop: boolean }) => stop
      ? api.post(`/agents/${encodeURIComponent(id)}/stop`)
      : api.delete(`/agents/${encodeURIComponent(id)}`),
    onSuccess: () => cache.invalidateQueries({ queryKey: ['agents'], predicate: query => query.queryKey[2] === workspaceId }),
  });

  return (
    <div className="space-y-4">
      <PageHeader
        title="Run history"
        description="Previous runs, newest first."
        actions={
          <button
            onClick={() => setShowNewAgent(true)}
            className="px-4 py-2 bg-primary text-on-primary cursor-pointer rounded-full hover:opacity-90 flex items-center gap-2 font-medium"
          >
            <Bot className="w-4 h-4" />
            New Agent
          </button>
        }
      />

      <DesktopPageNav label="Mission control views" links={[
        { label: 'Current runs', href: '/agents' },
        { label: 'History', href: '/agents/history', active: true },
      ]} />
      {!showNewAgent && spawn.isPending && <p role="status" className="text-sm text-on-surface-variant">Starting the agent…</p>}
      {!showNewAgent && spawn.error && <p role="alert" className="text-sm text-error">Could not start the agent. {spawn.error.message}</p>}
      {action.error && <p role="alert" className="text-sm text-error">{action.error.message}</p>}
      <div className="rounded-xl border border-outline-variant/60 bg-surface-container">
        {isError ? <p role="alert" className="p-4 text-sm">Run history could not be loaded. <button type="button" onClick={() => void refetch()} className="text-primary underline">Retry</button></p>
          : isLoading ? <p role="status" className="p-4 text-sm">Loading run history…</p>
          : agents.length === 0 ? <p className="p-4 text-sm">No agent runs yet.</p>
          : <ul className="divide-y divide-outline-variant/50">
              {agents.map(agent => <li key={agent.id} className="flex flex-wrap items-center justify-between gap-3 p-3">
                <div className="min-w-0 wrap-anywhere">
                  <div className="flex flex-wrap items-center gap-2">
                    <Link href={`/agents/view?id=${encodeURIComponent(agent.id)}`} className="font-semibold hover:text-primary">
                      {agent.topic || agent.role || agent.id.slice(0, 8)}
                    </Link>
                    <AgentStatusBadge status={agent.status} />
                  </div>
                  <p className="text-xs text-on-surface-variant">
                    {agent.role} · {agent.model} · {agent.iteration} model turns · <time dateTime={agent.createdAt}>{new Date(agent.createdAt).toLocaleString()}</time>
                  </p>
                </div>
                <div className="flex flex-wrap items-center gap-3 text-xs">
                  <Link href={`/runs/view?id=${encodeURIComponent(agent.sessionId)}`} className="text-primary underline">Run trace</Link>
                  <button type="button" className="text-error underline disabled:opacity-50" disabled={action.isPending}
                    onClick={() => action.mutate({ id: agent.id, stop: agent.status === 'running' })}>
                    {agent.status === 'running' ? 'Stop' : 'Remove'}
                  </button>
                </div>
              </li>)}
            </ul>}
      </div>

      {total > PAGE_SIZE && (
        <div className="flex flex-wrap items-center justify-between gap-2 text-sm text-on-surface-variant">
          <span className="font-mono text-[12px]">
            {offset + 1}–{Math.min(offset + PAGE_SIZE, total)} of {total}
          </span>
          <div className="flex items-center gap-2">
            <button
              type="button"
              onClick={() => setOffset((o) => Math.max(0, o - PAGE_SIZE))}
              disabled={offset === 0}
              className="flex items-center gap-1 px-3 py-1.5 rounded-full border border-outline-variant/20 hover:bg-surface-container-high disabled:opacity-40 disabled:cursor-not-allowed cursor-pointer"
            >
              <ChevronLeft className="w-4 h-4" />
              Prev
            </button>
            <button
              type="button"
              onClick={() => setOffset((o) => o + PAGE_SIZE)}
              disabled={!hasMore}
              className="flex items-center gap-1 px-3 py-1.5 rounded-full border border-outline-variant/20 hover:bg-surface-container-high disabled:opacity-40 disabled:cursor-not-allowed cursor-pointer"
            >
              Next
              <ChevronRight className="w-4 h-4" />
            </button>
          </div>
        </div>
      )}

      <NewAgentModal open={showNewAgent} submitting={spawn.isPending} error={spawn.error?.message}
        onClose={() => setShowNewAgent(false)} onSpawn={startAgent} />
    </div>
  );
}
