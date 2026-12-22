'use client';

import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { Bot, ChevronLeft, ChevronRight, Loader2, X } from 'lucide-react';
import Link from 'next/link';
import { useState } from 'react';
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
  onClose: () => void;
}

function NewAgentModal({ open, onClose }: NewAgentModalProps) {
  const [task, setTask] = useState('');
  const [role, setRole] = useState('general');
  const [model, setModel] = useState('');
  const [isSubmitting, setIsSubmitting] = useState(false);
  const [error, setError] = useState('');

  if (!open) return null;

  const handleSubmit = async () => {
    if (!task.trim()) return;
    setIsSubmitting(true);
    setError('');

    try {
      // Use the chat endpoint which routes through the root agent
      const _result = await api.post<{ response: string; agentId?: string; sessionId: string }>('/chat', {
        message: task,
      });

      onClose();
      setTask('');
      setRole('general');
      setModel('');
    } catch (err) {
      setError((err as Error).message);
    }

    setIsSubmitting(false);
  };

  return (
    <Portal>
    <div className="fixed inset-0 bg-black/50 flex items-center justify-center z-50">
      <div className="bg-surface-container rounded-xs shadow-xl border border-outline-variant/10 w-full max-w-lg mx-4 p-6">
        <div className="flex items-center justify-between mb-4">
          <h2 className="text-lg font-semibold text-on-surface lowercase term-prompt">New Agent</h2>
          <button onClick={onClose} className="p-1 text-on-surface-variant hover:text-on-surface cursor-pointer">
            <X className="w-5 h-5" />
          </button>
        </div>

        <div className="space-y-4">
          <div>
            <label className="block text-sm font-medium text-on-surface-variant mb-1">
              Task Description
            </label>
            <textarea
              value={task}
              onChange={e => setTask(e.target.value)}
              rows={3}
              className="w-full px-3 py-2 bg-surface-container-high border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
              placeholder="Describe what the agent should do..."
            />
          </div>

          <div className="grid grid-cols-2 gap-4">
            <div>
              <label className="block text-sm font-medium text-on-surface-variant mb-1">
                Role
              </label>
              <select
                value={role}
                onChange={e => setRole(e.target.value)}
                className="w-full px-3 py-2 bg-surface-container-high border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
              >
                <option value="general">General</option>
                <option value="coding">Coding</option>
                <option value="research">Research</option>
                <option value="review">Code Review</option>
                <option value="qa">QA Testing</option>
              </select>
            </div>
            <div>
              <label className="block text-sm font-medium text-on-surface-variant mb-1">
                Model (optional)
              </label>
              <input
                type="text"
                value={model}
                onChange={e => setModel(e.target.value)}
                className="w-full px-3 py-2 bg-surface-container-high border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary/40 focus:border-primary text-on-surface"
                placeholder="auto"
              />
            </div>
          </div>

          {error && (
            <p className="text-sm text-error">{error}</p>
          )}

          <div className="flex justify-end gap-2 pt-2">
            <button
              onClick={onClose}
              className="px-4 py-2 text-sm text-on-surface-variant hover:text-on-surface"
            >
              Cancel
            </button>
            <button
              onClick={handleSubmit}
              disabled={isSubmitting || !task.trim()}
              className="flex items-center gap-2 px-4 py-2 bg-linear-to-r from-primary to-primary-container text-on-primary cursor-pointer rounded-full hover:opacity-90 disabled:opacity-50 text-sm font-medium"
            >
              {isSubmitting ? (
                <Loader2 className="w-4 h-4 animate-spin" />
              ) : (
                <Bot className="w-4 h-4" />
              )}
              Spawn Agent
            </button>
          </div>
        </div>
      </div>
    </div>
    </Portal>
  );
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

  const { data, isLoading } = useQuery({
    queryKey: ['agents', offset, workspaceId],
    queryFn: async () => {
      try {
        return await api.get<AgentsResponse>(`/agents?limit=${PAGE_SIZE}&offset=${offset}`);
      } catch {
        return { agents: [], total: 0, limit: PAGE_SIZE, offset, hasMore: false };
      }
    },
    // Live agents only change on the first page; history is static, so we
    // only poll page 0. Slower cadence (5s) than the old 2s to cut churn.
    // Keep the previous page visible while the next loads to avoid flicker.
    refetchInterval: offset === 0 ? 5000 : false,
    placeholderData: keepPreviousData,
  });

  const agents = data?.agents ?? [];
  const total = data?.total ?? 0;
  const hasMore = data?.hasMore ?? false;

  const handleStop = async (agentId: string) => {
    try {
      await api.post(`/agents/${agentId}/stop`);
    } catch {
      // Ignore
    }
  };

  const handleRemove = async (agentId: string) => {
    try {
      await api.delete(`/agents/${agentId}`);
    } catch {
      // Ignore
    }
  };

  return (
    <div className="space-y-6">
      <PageHeader
        title="Run history"
        description="Every agent run, newest first, across all days. Today's runs and who started them are on Mission control."
        actions={
          <button
            onClick={() => setShowNewAgent(true)}
            className="px-4 py-2 bg-linear-to-r from-primary to-primary-container text-on-primary cursor-pointer rounded-full hover:opacity-90 flex items-center gap-2 font-medium"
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
      <div className="rounded-lg border border-outline-variant/60 bg-surface-container">
        {isLoading ? <p role="status" className="p-4 text-sm">Loading run history…</p>
          : agents.length === 0 ? <p className="p-4 text-sm">No agent runs yet.</p>
          : <ul className="divide-y divide-outline-variant/50">
              {agents.map(agent => <li key={agent.id} className="flex flex-wrap items-center justify-between gap-3 p-3">
                <div className="min-w-0 break-words">
                  <div className="flex flex-wrap items-center gap-2">
                    <Link href={`/agents/view?id=${encodeURIComponent(agent.id)}`} className="font-semibold hover:text-primary">
                      {agent.topic || agent.role || agent.id.slice(0, 8)}
                    </Link>
                    <AgentStatusBadge status={agent.status} />
                  </div>
                  <p className="text-xs text-on-surface-variant">
                    {agent.role} · {agent.model} · {agent.iteration} model turns · {new Date(agent.createdAt).toLocaleString()}
                  </p>
                </div>
                <div className="flex flex-wrap items-center gap-3 text-xs">
                  <Link href={`/runs/view?id=${encodeURIComponent(agent.sessionId)}`} className="text-primary underline">Run trace</Link>
                  {agent.status === 'running'
                    ? <button type="button" className="text-error underline" onClick={() => void handleStop(agent.id)}>Stop</button>
                    : <button type="button" className="text-error underline" onClick={() => void handleRemove(agent.id)}>Remove</button>}
                </div>
              </li>)}
            </ul>}
      </div>

      {total > PAGE_SIZE && (
        <div className="flex items-center justify-between text-sm text-on-surface-variant">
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

      <NewAgentModal open={showNewAgent} onClose={() => setShowNewAgent(false)} />
    </div>
  );
}
