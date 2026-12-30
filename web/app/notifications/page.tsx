'use client';

import { useQuery, useQueryClient } from '@tanstack/react-query';
import { AlertTriangle, Bell, Check, CheckCheck, Loader2, PauseCircle, RefreshCw } from 'lucide-react';
import Link, { type LinkProps } from 'next/link';
import { useRef, useState } from 'react';
import { AwayDigestCard } from '@/components/dashboard/away-digest';
import { WorkspaceLink } from '@/components/desktop/session-link';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { usePageOn } from '@/lib/modules';
import { useWorkspace, useWorkspaceId } from '@/lib/workspace-context';
import type { Notification } from '@/lib/types/notifications';
import { fmtUsd, periodWord, scopeTitle, type SpendPeriod, type SpendScopeKind } from '@/lib/spend-budgets';
import { cn } from '@/lib/utils';
import './notifications.css';

type Filter = 'unread' | 'all' | 'agents' | 'pipelines' | 'approvals' | 'budgets';

const FILTERS: { key: Filter; label: string }[] = [
  { key: 'unread', label: 'unread' },
  { key: 'all', label: 'all' },
  { key: 'agents', label: 'agents' },
  { key: 'pipelines', label: 'pipelines' },
  { key: 'approvals', label: 'approvals' },
  { key: 'budgets', label: 'budgets' },
];

const PAGE_SIZE = 50;
/** Same cadence as the header bell; both read the `['notifications']` key. */
const POLL_MS = 30_000;

type ListResponse = { notifications?: Notification[]; unreadCount?: number; error?: string };
type MutationResponse = { success?: boolean; error?: string };

/** The server-side filter for a tab: paging happens over the filtered set. */
function queryFor(filter: Filter, offset: number): string {
  const q = new URLSearchParams({ limit: String(PAGE_SIZE), offset: String(offset) });
  if (filter === 'unread') q.set('unread', '1');
  else if (filter === 'agents') q.set('type', 'agent');
  else if (filter === 'pipelines') q.set('type', 'pipeline');
  else if (filter === 'approvals') q.set('type', 'approval');
  else if (filter === 'budgets') q.set('type', 'spend_budget');
  return `/notifications?${q.toString()}`;
}

/**
 * Where a notification leads. Producers (worker-spawner, pipeline-manager,
 * approval-manager) put the id of the thing that happened in `metadata`;
 * the inbox turns that into the page that shows it.
 */
function linkFor(n: Notification): { href: string; label: string } | null {
  const m = n.metadata ?? {};
  if (n.type === 'companion' && typeof m.goalId === 'string') return { href: `/companion?goal=${encodeURIComponent(m.goalId)}`, label: 'open supervised goal' };
  if (typeof m.skillId === 'string') return { href: '/skills', label: 'open skills' };
  // Spend budgets (src/security/spend-budgets.ts notify): the budgets card.
  if (typeof m.budgetId === 'string') return { href: '/settings?tab=usage#budgets', label: 'open budgets' };
  if (typeof m.workerId === 'string') return { href: `/agents/view?id=${encodeURIComponent(m.workerId)}`, label: 'open agent' };
  if (typeof m.pipelineId === 'string') {
    return { href: `/pipelines?pipeline=${encodeURIComponent(m.pipelineId)}`, label: 'open pipeline run' };
  }
  if (typeof m.sessionId === 'string') {
    return { href: `/chat?session=${encodeURIComponent(m.sessionId)}`, label: typeof m.requestId === 'string' ? 'review in session' : 'open session' };
  }
  if (typeof m.connectionChangeId === 'string' && typeof m.spaceId === 'string') {
    return { href: `/spaces/${encodeURIComponent(m.spaceId)}/changes?change=${encodeURIComponent(m.connectionChangeId)}`, label: 'open change' };
  }
  if (typeof m.taskId === 'string') return { href: `/tasks?list=all&task=${encodeURIComponent(m.taskId)}`, label: 'open to-do' };
  if (typeof m.requestId === 'string') return { href: '/chat', label: 'open chat' };
  return null;
}

/** What happened in no known workspace has a plain address. */
function RowLink({ workspaceId, ...props }: LinkProps & { workspaceId?: string | null }) {
  return workspaceId ? <WorkspaceLink {...props} workspaceId={workspaceId} /> : <Link {...props} />;
}

function toneFor(type: string): string {
  if (type === 'spend_budget_paused') return 'text-error';
  if (type === 'spend_budget_warning') return 'text-warning';
  if (type.endsWith('_error') || type.endsWith('_failed')) return 'text-error';
  if (type === 'approval_required') return 'text-primary';
  if (type.endsWith('_complete')) return 'text-tertiary';
  return 'text-on-surface-variant';
}

/** Readable type label; raw type otherwise. */
const TYPE_LABELS: Record<string, string> = {
  spend_budget_warning: 'budget warning',
  spend_budget_paused: 'budget reached · agents paused',
  space_change_waiting: 'to approve',
  space_change_done: 'change done',
  space_change_failed: 'change failed',
  space_change_unclear: 'change unclear · to clear up',
  space_change_cleared_up: 'change cleared up',
  space_change_stopped: 'change stopped',
  space_change_rejected: 'change rejected',
  space_change_returned: 'change returned',
  space_change_expired: 'change expired',
  skill_unavailable: 'skill gone',
};

/** Spend-vs-limit line for a spend budget notification, from its metadata. */
function budgetLine(n: Notification): string | null {
  const m = n.metadata ?? {};
  if (typeof m.budgetId !== 'string' || typeof m.spentUsd !== 'number' || typeof m.limitUsd !== 'number') return null;
  const scope = scopeTitle({
    scopeKind: (m.scopeKind as SpendScopeKind) ?? 'user',
    scopeRef: typeof m.scopeRef === 'string' ? m.scopeRef : null,
  });
  const period = m.period === 'day' || m.period === 'month' ? (m.period as SpendPeriod) : null;
  return `${scope}${period ? ` · ${periodWord(period)}` : ''} · ${fmtUsd(m.spentUsd)} of ${fmtUsd(m.limitUsd)}`;
}

function when(iso: string): string {
  const d = new Date(iso);
  const sameDay = d.toDateString() === new Date().toDateString();
  return sameDay
    ? d.toLocaleTimeString(undefined, { hour: '2-digit', minute: '2-digit' })
    : d.toLocaleString(undefined, { month: 'short', day: 'numeric', hour: '2-digit', minute: '2-digit' });
}

/** A 200 that says no is still a failure; `api.post` only throws on non-2xx. */
function assertOk(res: MutationResponse): void {
  if (res.error) throw new Error(res.error);
  if (res.success === false) throw new Error('Notification not found');
}

export default function NotificationsPage() {
  const workspace = useWorkspaceId();
  return <Activity key={workspace} />;
}

function Activity() {
  const pageOn = usePageOn();
  const { activeWorkspace } = useWorkspace();
  const [showSummary, setShowSummary] = useState(false);
  const queryClient = useQueryClient();
  const [filter, setFilter] = useState<Filter>('unread');
  // Pages after the first, loaded on demand; reset whenever the filter changes.
  const [older, setOlder] = useState<Notification[]>([]);
  const [pageHasMore, setPageHasMore] = useState<boolean | null>(null);
  const [loadingMore, setLoadingMore] = useState(false);
  const [error, setError] = useState('');
  const pageSequence = useRef(0);

  // The first page is a react-query entry under the same root key the header
  // bell uses, so a mutation here invalidates the bell and a mutation in the
  // bell invalidates this page. The poll is the live update — nothing pushes
  // notifications to the browser today.
  const { data, error: loadError, isLoading, isFetching, refetch } = useQuery({
    queryKey: ['notifications', 'inbox', filter],
    queryFn: () => api.get<ListResponse>(queryFor(filter, 0)),
    refetchInterval: POLL_MS,
  });

  const firstPage = data?.notifications ?? [];
  const hasMore = pageHasMore ?? firstPage.length === PAGE_SIZE;
  const unreadCount = data?.unreadCount ?? 0;
  const seen = new Set<string>();
  const items = [...firstPage, ...older].filter((n) => (seen.has(n.id) ? false : (seen.add(n.id), true)));

  const invalidate = () => queryClient.invalidateQueries({ queryKey: ['notifications'] });
  const changeFilter = (next: Filter) => {
    if (next === filter) return;
    pageSequence.current += 1;
    setFilter(next);
    setOlder([]);
    setPageHasMore(null);
    setLoadingMore(false);
    setError('');
  };

  const loadOlder = async () => {
    const sequence = pageSequence.current;
    setLoadingMore(true);
    try {
      const res = await api.get<ListResponse>(queryFor(filter, items.length));
      if (sequence !== pageSequence.current) return;
      if (res.error) throw new Error(res.error);
      const page = res.notifications ?? [];
      setOlder((xs) => [...xs, ...page]);
      setPageHasMore(page.length === PAGE_SIZE);
      setError('');
    } catch (err) {
      if (sequence === pageSequence.current) setError((err as Error).message);
    } finally {
      if (sequence === pageSequence.current) setLoadingMore(false);
    }
  };

  const markRead = async (id: string) => {
    const target = items.find((x) => x.id === id);
    if (!target || target.read) return;
    // Optimistic on both halves of the list; the invalidate afterwards
    // restores the server's truth either way.
    setOlder((xs) => xs.map((x) => (x.id === id ? { ...x, read: true } : x)));
    queryClient.setQueryData<ListResponse>(['notifications', 'inbox', filter], (old) =>
      old
        ? {
            ...old,
            notifications: (old.notifications ?? []).map((x) => (x.id === id ? { ...x, read: true } : x)),
            unreadCount: Math.max(0, (old.unreadCount ?? 1) - 1),
          }
        : old,
    );
    try {
      assertOk(await api.post<MutationResponse>(`/notifications/${id}/read`));
      setError('');
    } catch (err) {
      setError((err as Error).message);
    } finally {
      void invalidate();
    }
  };

  const markAllRead = async () => {
    setOlder((xs) => xs.map((x) => ({ ...x, read: true })));
    queryClient.setQueryData<ListResponse>(['notifications', 'inbox', filter], (old) =>
      old ? { ...old, notifications: (old.notifications ?? []).map((x) => ({ ...x, read: true })), unreadCount: 0 } : old,
    );
    try {
      assertOk(await api.post<MutationResponse>('/notifications/read-all'));
      setError('');
    } catch (err) {
      setError((err as Error).message);
    } finally {
      void invalidate();
    }
  };

  // Under "unread", a row marked read is gone from the server's view; keep it
  // out of the list too rather than showing a read row in an unread inbox.
  const visible = filter === 'unread' ? items.filter((n) => !n.read) : items;

  return (
    <div className="activity-inbox mx-auto max-w-4xl space-y-4">
      <PageHeader
        title="Activity"
        actions={
          <div className="flex items-center gap-2">
            <button
              onClick={() => refetch()}
              className="p-1.5 text-on-surface-variant hover:text-on-surface rounded-xs hover:bg-surface-container"
              aria-label="Refresh"
            >
              <RefreshCw className={cn('w-4 h-4', isFetching && 'animate-spin')} />
            </button>
            {unreadCount > 0 && (
              <button
                onClick={markAllRead}
                className="flex items-center gap-1.5 px-3 py-1.5 text-sm rounded-xs border border-outline-variant/20 hover:bg-surface-container-high text-on-surface"
              >
                <CheckCheck className="w-3.5 h-3.5" /> mark all read
              </button>
            )}
          </div>
        }
      />

      {(error || loadError || data?.error) && (
        <div role="alert" className="rounded-lg border border-error/20 bg-error/10 px-4 py-3 text-sm text-error">
          {error || loadError?.message || data?.error}
          {error && <button onClick={() => setError('')} className="ml-2 underline">Dismiss</button>}
        </div>
      )}

      <div className="activity-toolbar flex flex-wrap items-start gap-2">
        <div role="group" aria-label="Activity filters" className="flex flex-1 flex-wrap items-center gap-1.5">
        {FILTERS.map((f) => (
          <button
            key={f.key}
            onClick={() => changeFilter(f.key)}
            aria-pressed={filter === f.key}
            className={`min-h-8 rounded-full px-3 text-xs capitalize ${filter === f.key ? 'bg-primary-container font-medium text-on-primary-container' : 'text-on-surface-variant hover:bg-surface-container-high'}`}
          >
            {f.label}
            {f.key === 'unread' && unreadCount > 0 && <span className="ml-1 text-[10px] opacity-70">{unreadCount}</span>}
          </button>
        ))}
        </div>
        <button type="button" className="min-h-8 rounded-lg px-2 text-xs text-primary hover:bg-surface-container-high" aria-expanded={showSummary} onClick={() => setShowSummary(value => !value)}>{showSummary ? 'Hide visit summary' : 'Show visit summary'}</button>
      </div>
      {showSummary && <AwayDigestCard />}

      {isLoading ? (
        <div className="flex items-center justify-center py-20">
          <RefreshCw className="w-6 h-6 animate-spin text-on-surface-variant" />
        </div>
      ) : visible.length === 0 ? (
        <div className="py-10 text-center animate-enter">
          <p aria-hidden className="text-2xl text-on-surface-variant/40"><Bell className="w-6 h-6 inline" /></p>
          <p className="mt-2 text-sm text-on-surface-variant/70">
            {filter === 'unread' ? 'nothing unread — you are caught up' : 'no notifications here'}
          </p>
        </div>
      ) : (
        <ul className="divide-y divide-outline-variant/50 rounded-xl border border-outline-variant bg-surface-container-low">
          {visible.map((n) => {
            // A remote selection still shows this installation's personal inbox.
            // Its task, run and session IDs do not address the remote workspace.
            const localDestination = activeWorkspace && activeWorkspace.kind !== 'remote'
              && (n.type !== 'companion' || activeWorkspace.kind === 'personal' || !!n.workspaceId);
            const elsewhere = !!n.workspaceId && !!n.workspaceName && n.workspaceId !== activeWorkspace?.id;
            const link = localDestination ? linkFor(n) : null;
            const typeLabel = TYPE_LABELS[n.type] ?? n.type.replaceAll('_', ' ');
            return (
              <li
                key={n.id}
                className={cn('flex items-start gap-3 px-4 py-3', !n.read && 'bg-primary-container/20')}
                data-testid="notification-row"
                data-read={n.read ? 'true' : 'false'}
              >
                {n.type === 'spend_budget_paused' ? (
                  <PauseCircle aria-hidden className={cn('mt-0.5 w-4 h-4 shrink-0', n.read ? 'text-outline' : 'text-error')} />
                ) : n.type === 'spend_budget_warning' ? (
                  <AlertTriangle aria-hidden className={cn('mt-0.5 w-4 h-4 shrink-0', n.read ? 'text-outline' : 'text-warning')} />
                ) : (
                  <span aria-hidden className={cn('mt-1.5 shrink-0 dot', !n.read ? 'dot-ok dot-live text-tertiary' : 'dot-idle')} />
                )}
                <div className="flex-1 min-w-0">
                  <div className="activity-row-title flex items-baseline gap-x-2 gap-y-1 flex-wrap">
                    <p className={cn('text-sm', n.read ? 'text-on-surface-variant' : 'text-on-surface font-medium')}>{n.title}</p>
                    {typeLabel.toLowerCase() !== n.title.trim().toLowerCase() && <span className={cn('text-xs', toneFor(n.type))}>{typeLabel}</span>}
                    <time className="activity-time text-xs text-on-surface-variant ml-auto" dateTime={n.createdAt} suppressHydrationWarning>{when(n.createdAt)}</time>
                  </div>
                  {n.body && <p className="text-sm text-on-surface-variant mt-1 whitespace-pre-wrap [overflow-wrap:anywhere]">{n.body}</p>}
                  {budgetLine(n) && <p className="text-[11px] text-on-surface-variant mt-0.5 tabular-nums">{budgetLine(n)}</p>}
                  <div className="flex items-center gap-3 mt-1.5">
                    {link && pageOn(link.href) && (
                      // Client-side navigation keeps the mark-read request alive;
                      // a full-page <a> would tear it down mid-flight.
                      <RowLink href={link.href} workspaceId={n.workspaceId} onClick={() => { void markRead(n.id); }} className="text-[11px] text-primary hover:underline">
                        {link.label}{elsewhere && ` in ${n.workspaceName}`} →
                      </RowLink>
                    )}
                    {!n.read && (
                      <button onClick={() => markRead(n.id)} className="text-[11px] inline-flex items-center gap-1 text-on-surface-variant hover:text-on-surface">
                        <Check className="w-3 h-3" /> mark read
                      </button>
                    )}
                  </div>
                </div>
              </li>
            );
          })}
        </ul>
      )}

      {!isLoading && hasMore && (
        <div className="flex justify-center">
          <button
            onClick={loadOlder}
            disabled={loadingMore}
            className="flex items-center gap-1.5 px-3 py-1.5 text-sm rounded-xs border border-outline-variant/20 hover:bg-surface-container-high disabled:opacity-50 text-on-surface"
          >
            {loadingMore ? <Loader2 className="w-3.5 h-3.5 animate-spin" /> : null} load older
          </button>
        </div>
      )}
    </div>
  );
}
