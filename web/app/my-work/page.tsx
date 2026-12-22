'use client';

import { useQuery } from '@tanstack/react-query';
import { ArrowRight, ClipboardList } from 'lucide-react';
import { useRouter } from 'next/navigation';
import { useNavigate } from 'react-router-dom';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { useWorkspace } from '@/lib/workspace-context';
import type { MyWorkResponse } from '../../../src/shared/types';
import './my-work.css';

const PRIORITY = ['', 'low', 'medium', 'high'];

/**
 * "My work" (coworking spec §9.3): the open tasks assigned to me, in every
 * space I belong to and in my personal workspaces, grouped by space. A task
 * opens on its board, in its workspace.
 */
export default function MyWorkPage() {
  const router = useRouter();
  const navigate = useNavigate();
  const { activeWorkspace, switchWorkspace, workspaces } = useWorkspace();
  const workQ = useQuery({
    queryKey: ['me', 'work'],
    queryFn: () => api.get<MyWorkResponse>('/me/work'),
  });
  const groups = workQ.data?.groups ?? [];
  const total = groups.reduce((n, g) => n + g.tasks.length, 0);

  const open = (workspaceId: string | null, taskId: string) => {
    const target = workspaceId ?? workspaces.find((w) => w.isDefault)?.id;
    const href = `/tasks?list=all&task=${encodeURIComponent(taskId)}`;
    if (target && target !== activeWorkspace?.id) {
      switchWorkspace(target);
      // Side panes belong to the previous workspace. Open the task in the new workspace's main window.
      navigate(href);
    } else {
      router.push(href);
    }
  };

  return (
    <div className="assigned-work mx-auto max-w-4xl space-y-4">
      <DesktopPageNav label="To-do views" links={[
        { label: 'Lists and board', href: '/tasks' },
        { label: 'Assigned to me', href: '/my-work', active: true },
      ]} />
      <PageHeader title="Assigned to me" badge={<span className="rounded-full bg-surface-container-high px-2 py-1 text-xs text-on-surface-variant">All spaces</span>} />
      {workQ.error && (
        <div role="alert" className="px-3 py-2 border border-error/40 bg-error/10 rounded-xs text-[12px] text-error">! {(workQ.error as Error).message}</div>
      )}
      {workQ.isLoading && <p role="status" className="text-sm text-on-surface-variant">Loading your to-dos…</p>}
      {!workQ.isLoading && !workQ.error && total === 0 && (
        <p className="flex items-center gap-2 rounded-xl border border-outline-variant p-4 text-sm text-on-surface-variant" data-testid="my-work-empty"><ClipboardList size={18} aria-hidden /> Nothing assigned to you right now.</p>
      )}
      {groups.map((g) => (
        <section key={g.workspaceId ?? 'personal'} aria-label={g.name} className="space-y-2" data-testid="my-work-group">
          <h2 className="flex flex-wrap items-baseline gap-2 px-1 text-sm font-medium text-on-surface [overflow-wrap:anywhere]">
            {g.name}<span className="text-xs font-normal text-on-surface-variant">{g.kind !== 'shared' && g.name !== 'Personal' && 'Personal · '}{g.tasks.length} {g.tasks.length === 1 ? 'to-do' : 'to-dos'}</span>
          </h2>
          <ul className="divide-y divide-outline-variant/50 rounded-xl border border-outline-variant bg-surface-container-low">
            {g.tasks.map((t) => (
              <li key={t.id}><button
                type="button"
                onClick={() => open(g.workspaceId, t.id)}
                aria-label={`Open ${t.title} in ${g.name}`}
                className="assigned-work-row grid w-full items-center gap-2 px-3 py-3 text-left text-sm hover:bg-surface-container-high focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-primary"
                data-testid="my-work-task"
              >
                <span className="min-w-0 text-on-surface [overflow-wrap:anywhere]">{t.title}</span>
                <span className="assigned-work-meta flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-on-surface-variant">
                  {t.priority > 0 && <span className="text-tertiary">{PRIORITY[t.priority]}</span>}
                  <span>{t.status.replaceAll('_', ' ')}</span>
                  {t.dueAt && <span>Due {new Date(t.dueAt).toLocaleDateString()}</span>}
                </span>
                <ArrowRight size={15} aria-hidden className="assigned-work-arrow text-primary" />
              </button></li>
            ))}
          </ul>
        </section>
      ))}
    </div>
  );
}
