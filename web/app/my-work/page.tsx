'use client';

import { useQuery } from '@tanstack/react-query';
import { useRouter } from 'next/navigation';
import { useNavigate } from 'react-router-dom';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { cn } from '@/lib/utils';
import { useWorkspace } from '@/lib/workspace-context';
import type { MyWorkResponse } from '../../../src/shared/types';

const PRIORITY = ['', 'low', 'medium', 'high'];

/**
 * "My work" (coworking spec §9.3): the open tasks assigned to me, in every
 * space I belong to and in my personal workspaces, grouped by space. A task
 * opens on its board, in its workspace.
 */
export default function MyWorkPage() {
  const router = useRouter();
  const navigate = useNavigate();
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const { activeWorkspace, switchWorkspace, workspaces } = useWorkspace();
  const workQ = useQuery({
    queryKey: ['me', 'work'],
    queryFn: () => api.get<MyWorkResponse>('/me/work'),
  });
  const groups = workQ.data?.groups ?? [];
  const total = groups.reduce((n, g) => n + g.tasks.length, 0);

  const open = (workspaceId: string | null, taskId: string) => {
    const target = workspaceId ?? workspaces.find((w) => w.isDefault)?.id;
    const href = desktop ? `/tasks?list=all&task=${encodeURIComponent(taskId)}` : '/tasks';
    if (target && target !== activeWorkspace?.id) {
      switchWorkspace(target);
      // Side panes belong to the previous workspace. Open the task in the new workspace's main window.
      navigate(href);
    } else {
      router.push(href);
    }
  };

  return (
    <div className={cn("space-y-6 max-w-4xl", desktop ? "font-sans" : "font-mono")}>
      <DesktopPageNav label="To-do views" links={[
        { label: 'Lists and board', href: '/tasks' },
        { label: 'Assigned to me', href: '/my-work', active: true },
      ]} />
      <PageHeader title={desktop ? 'Assigned to me' : 'my work'}
        description={desktop ? 'Open to-dos grouped by workspace.' : 'open tasks assigned to you, across your spaces'}
        badge={desktop && <span className="shrink-0 rounded-full bg-surface-container-high px-2.5 py-1 text-xs text-on-surface-variant">All spaces</span>} />
      {workQ.error && (
        <div role="alert" className="px-3 py-2 border border-error/40 bg-error/10 rounded-xs text-[12px] text-error">! {(workQ.error as Error).message}</div>
      )}
      {workQ.isLoading && <p className="text-on-surface-variant text-[12px]">loading…</p>}
      {!workQ.isLoading && total === 0 && (
        <p className="text-on-surface-variant text-[12px]" data-testid="my-work-empty">nothing assigned to you right now.</p>
      )}
      {groups.map((g) => (
        <section key={g.workspaceId ?? 'personal'} aria-label={g.name} className="space-y-2" data-testid="my-work-group">
          <h2 className="section-label">{g.kind === 'shared' ? `${g.name}` : `${g.name} (personal)`} · {g.tasks.length}</h2>
          <div className={cn("divide-y divide-outline-variant/20", desktop ? "rounded-lg border border-outline-variant/40 bg-surface" : "term-frame rounded-xs")}>
            {g.tasks.map((t) => (
              <button
                key={t.id}
                type="button"
                onClick={() => open(g.workspaceId, t.id)}
                aria-label={desktop ? `Open ${t.title} in ${g.name}` : undefined}
                className="w-full flex items-center gap-3 px-3 py-2 text-left text-[13px] hover:bg-surface-container-high cursor-pointer"
                data-testid="my-work-task"
              >
                <span className="text-on-surface flex-1 min-w-0 truncate">{t.title}</span>
                {t.priority > 0 && <span className="text-[11px] text-tertiary">{PRIORITY[t.priority]}</span>}
                <span className="text-[11px] text-on-surface-variant">{t.status.replace('_', ' ')}</span>
                {t.dueAt && <span className="text-[11px] text-on-surface-variant">due {new Date(t.dueAt).toLocaleDateString()}</span>}
              </button>
            ))}
          </div>
        </section>
      ))}
    </div>
  );
}
