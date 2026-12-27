'use client';

import { useQuery } from '@tanstack/react-query';
import { CalendarDays, CircleAlert, CircleCheck, History, Hourglass, X } from 'lucide-react';
import Link from 'next/link';
import type { ReactNode } from 'react';
import { calendarEventsKey, fetchCalendarEvents, timeLabel } from '@/components/calendar/model';
import { browserTimezone, localToday, type Todo } from '@/components/todos/model';
import { api } from '@/lib/api';
import { dismissBrief, type SavedTime, savedText, useBrief } from '@/lib/daily-brief';
import { usePageOn } from '@/lib/modules';
import { useNeedsYou } from '@/lib/needs-you';
import { useWorkspace } from '@/lib/workspace-context';
import { todayParts } from '../../../src/shared/tasks/smart-lists';

interface Digest {
  agents: { completed: unknown[]; failed: unknown[] };
  pipelines: { status: string }[];
  jobs: { status: string }[];
  saved?: SavedTime;
}

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

/**
 * The day in one card on the home page, at the first use of the day or after
 * three hours away. It reads what other pages already show and calls no model;
 * the card stays one card and updates in place until it is closed.
 */
export function DailyBrief() {
  const brief = useBrief();
  const { activeWorkspace } = useWorkspace();
  if (!brief?.open || activeWorkspace?.kind !== 'personal') return null;
  return <BriefCard since={brief.since} workspaceId={activeWorkspace.id} />;
}

function BriefCard({ since, workspaceId }: { since: number | null; workspaceId: string }) {
  const pageOn = usePageOn();
  const now = new Date();
  const day = localToday(now);
  const needs = useNeedsYou();
  const todos = useQuery({
    queryKey: ['desktop-open-todos', workspaceId],
    queryFn: () => api.get<{ tasks: Todo[] }>('/tasks?doneLimit=0'),
    enabled: pageOn('/tasks'),
  });
  const events = useQuery({
    queryKey: calendarEventsKey(workspaceId, [day]),
    queryFn: () => fetchCalendarEvents([day]),
    enabled: pageOn('/calendar'),
    retry: false,
  });
  const digest = useQuery({
    queryKey: ['digest', 'brief', since, workspaceId],
    queryFn: () => api.get<Digest>(since ? `/digest/away?since=${encodeURIComponent(new Date(since).toISOString())}` : '/digest/away'),
    retry: false,
  });

  const parts = todos.data?.tasks && todayParts(todos.data.tasks, now, browserTimezone());
  const next = events.data?.events
    .filter((e) => !e.allDay && e.responseStatus !== 'declined' && Date.parse(e.end ?? e.start) >= now.getTime())
    .sort((a, b) => Date.parse(a.start) - Date.parse(b.start))[0];
  const d = digest.data?.agents ? digest.data : undefined;
  const finished = d ? d.agents.completed.length + d.pipelines.filter((p) => p.status === 'completed').length + d.jobs.filter((j) => j.status === 'done').length : 0;
  const failed = d ? d.agents.failed.length + d.pipelines.filter((p) => p.status === 'failed').length + d.jobs.filter((j) => j.status !== 'done').length : 0;

  const lines: { key: string; icon: typeof History; href: string; text: ReactNode }[] = [];
  const waiting = needs.data?.items.length ?? 0;
  if (waiting > 0) lines.push({ key: 'needs', icon: CircleAlert, href: '/today', text: `${plural(waiting, 'thing')} ${waiting === 1 ? 'needs' : 'need'} you` });
  if (parts) {
    const todo = [
      parts.overdue.length > 0 ? `${parts.overdue.length} overdue` : '',
      parts.due.length > 0 ? `${parts.due.length} due today` : '',
      parts.picked.length > 0 ? `${parts.picked.length} in My Day` : '',
    ].filter(Boolean).join(', ');
    if (todo) lines.push({ key: 'todos', icon: CircleCheck, href: '/today', text: `To-dos: ${todo}` });
  }
  if (next) lines.push({ key: 'event', icon: CalendarDays, href: '/calendar', text: `Next: ${timeLabel(next)} ${next.title}` });
  if (finished + failed > 0) {
    const what = [finished > 0 ? `${finished} finished` : '', failed > 0 ? `${failed} failed` : ''].filter(Boolean).join(', ');
    lines.push({ key: 'away', icon: History, href: '/notifications', text: `While you were away: ${what}` });
  }
  if (d?.saved) lines.push({ key: 'saved', icon: Hourglass, href: '/notifications', text: savedText(d.saved) });

  // "Nothing to report" only when everything that was asked for answered.
  const asked = [needs, digest, ...(pageOn('/tasks') ? [todos] : []), ...(pageOn('/calendar') ? [events] : [])];
  const loading = asked.some((q) => q.isLoading);
  const unread = asked.some((q) => q.isError);

  return (
    <section className="rounded-xl border border-outline-variant bg-surface-container-low px-4 py-3 text-left text-sm text-on-surface [text-shadow:none]" aria-label="Daily brief" data-testid="daily-brief">
      <div className="flex items-center gap-2">
        <h2 className="section-label">Your day</h2>
        <button type="button" onClick={dismissBrief} className="ml-auto -mr-1 rounded p-1 text-on-surface-variant hover:bg-surface-container-high" aria-label="Close the daily brief">
          <X className="h-4 w-4" aria-hidden />
        </button>
      </div>
      <ul className="mt-1 space-y-1">
        {lines.map(({ key, icon: Icon, href, text }) => (
          <li key={key}>
            <Link href={href} className="flex items-start gap-2 hover:underline"><Icon className="mt-0.5 h-4 w-4 shrink-0 text-primary" aria-hidden /><span className="min-w-0">{text}</span></Link>
          </li>
        ))}
      </ul>
      {lines.length === 0 && <p className="mt-1 text-on-surface-variant">{loading ? 'Reading your day…' : unread ? 'Your day could not be read just now.' : 'Nothing needs you and nothing is due.'}</p>}
      {lines.length > 0 && unread && <p className="mt-1 text-xs text-on-surface-variant">Some of this could not be read just now.</p>}
    </section>
  );
}
