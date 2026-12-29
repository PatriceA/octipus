import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useState } from 'react';
import { api } from '@/lib/api';

interface SettleActions {
  cleanWorktrees: boolean;
  stopProcesses: boolean;
}

const CHOICES: { key: keyof SettleActions; label: string; hint: string }[] = [
  {
    key: 'stopProcesses',
    label: 'Stop background commands the session started',
    hint: 'Such as a development server. Only commands this session started itself are stopped.',
  },
  {
    key: 'cleanWorktrees',
    label: 'Remove the worktrees made for the session',
    hint: 'A worktree stays if it has uncommitted or ignored files, or commits that are neither pushed nor merged. Branches are kept.',
  },
];

/** What a session of this workspace does when it settles. Saved at once, apart from the rest of the setup. */
export function WorkspaceSettleActions({ workspaceId }: { workspaceId: string }) {
  const cache = useQueryClient();
  const key = ['workspace-settle-actions', workspaceId];
  const path = `/me/workspaces/${encodeURIComponent(workspaceId)}/settle-actions`;
  const query = useQuery({ queryKey: key, queryFn: () => api.get<SettleActions>(path), retry: false });
  // What is being saved shows at once; a refusal brings the stored choice back.
  const [pending, setPending] = useState<SettleActions | null>(null);
  const [error, setError] = useState('');

  const shown = pending ?? query.data;

  async function save(next: SettleActions) {
    setPending(next);
    setError('');
    try {
      cache.setQueryData(key, await api.put<SettleActions>(path, next));
    } catch (problem) {
      setError(`Not saved. ${problem instanceof Error ? problem.message : String(problem)}`);
    } finally {
      setPending(null);
    }
  }

  return <section className="setup-card project-form" aria-labelledby="setup-settle-title">
    <h2 id="setup-settle-title">When a session settles</h2>
    <p className="project-hint">A session settles when you settle it, when its pull request merges, or after 7 days without activity. Kept sessions do not settle.</p>
    {query.isError && <p role="alert" className="project-error">{query.error.message}</p>}
    {CHOICES.map(choice => <div key={choice.key}>
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={shown?.[choice.key] ?? false} disabled={!query.data || pending !== null}
          aria-describedby={`setup-settle-${choice.key}`}
          onChange={event => { if (query.data) void save({ ...query.data, [choice.key]: event.target.checked }); }} />
        {choice.label}
      </label>
      <p id={`setup-settle-${choice.key}`} className="project-hint">{choice.hint}</p>
    </div>)}
    {error && <p role="alert" className="project-error">{error}</p>}
  </section>;
}
