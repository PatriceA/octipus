import { useQuery } from '@tanstack/react-query';
import { ArrowRight, BookOpen, MessageSquare, Plus, Sun } from 'lucide-react';
import Link from 'next/link';
import { useState } from 'react';
import { SessionLink } from './session-link';
import { openSessionsLauncher } from './launcher-navigation';
import { useSessionValue } from '@/components/chat/use-session-value';
import { OnboardingGuide } from '@/components/onboarding/onboarding-guide';
import { browserTimezone, type Todo } from '@/components/todos/model';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { usePageOn } from '@/lib/modules';
import { useWorkspace } from '@/lib/workspace-context';
import { todayParts } from '../../../src/shared/tasks/smart-lists';
import { workspaceDeskSchema } from '../../../src/shared/workspace-desk';

export function DesktopHome() {
  const { user } = useAuth();
  const { activeWorkspace, access } = useWorkspace();
  const pageOn = usePageOn();
  const personal = activeWorkspace?.kind === 'personal';
  const companion = useCompanionChat();
  const remote = activeWorkspace?.kind === 'remote';
  const canChat = !!activeWorkspace && !remote && pageOn('/chat');
  const canSeeToday = !!activeWorkspace && !remote && pageOn('/today');
  const [empty, setEmpty] = useState(false);
  const [pendingDraft] = useSessionValue<string | null>('pending-draft', null, null);

  const sessions = useQuery({
    queryKey: ['workspace-desk', activeWorkspace?.id],
    queryFn: async () => workspaceDeskSchema.parse(await api.get('/sessions/desk')),
    enabled: personal && canChat && !empty,
    retry: false,
  });
  const tasks = useQuery({
    queryKey: ['desktop-open-todos', activeWorkspace?.id],
    queryFn: () => api.get<{ tasks: Todo[] }>('/tasks?doneLimit=0'),
    enabled: canSeeToday && pageOn('/tasks') && !empty,
  });

  const now = new Date();
  const hour = now.getHours();
  const greeting = hour < 12 ? 'Good morning' : hour < 18 ? 'Good afternoon' : 'Good evening';
  const parts = tasks.data?.tasks && todayParts(tasks.data.tasks, now, browserTimezone());
  const remaining = parts && parts.overdue.length + parts.due.length + parts.picked.length;
  const recent = [...(sessions.data?.sessions ?? [])]
    .filter(session => session.id !== companion.data?.supervisorSessionId)
    .sort((a, b) => Date.parse(b.updatedAt) - Date.parse(a.updatedAt)).slice(0, 3);

  return <section className="workspace-home" aria-label="Desktop">
    <button className="workspace-home-toggle" type="button" onClick={() => setEmpty(value => !value)}>
      {empty ? 'Show workspace' : 'Show empty ocean'}
    </button>
    {!empty && <div className="workspace-home-content">
      <p className="text-sm text-[#c2e0db]">
        {now.toLocaleDateString(undefined, { weekday: 'long', month: 'long', day: 'numeric' })}
      </p>
      <h1>{greeting}{user?.username && `, ${user.username}`}</h1>
      <div className="grid gap-2">
        {canChat && access.canWrite && <SessionLink className="workspace-home-action primary" href={pendingDraft ? `/chat?session=${encodeURIComponent(pendingDraft)}` : "/chat?new=1"}>
          <Plus size={19} aria-hidden />{pendingDraft ? 'Continue your draft' : 'Start a session'}<ArrowRight size={17} aria-hidden />
        </SessionLink>}
        {canChat && <button type="button" className="workspace-home-action" onClick={openSessionsLauncher}>
          <MessageSquare size={19} aria-hidden />Browse sessions<ArrowRight size={17} aria-hidden />
        </button>}
        {canSeeToday && <Link className="workspace-home-action" href="/today">
          <Sun size={19} aria-hidden />Today
          {remaining !== undefined && <span className="text-sm text-[#c2e0db]">{remaining} {remaining === 1 ? 'to-do' : 'to-dos'} left</span>}
          <ArrowRight size={17} aria-hidden />
        </Link>}
        {remote && pageOn('/rooms') && <Link className="workspace-home-action" href="/rooms">
          <MessageSquare size={19} aria-hidden />Rooms<ArrowRight size={17} aria-hidden />
        </Link>}
        <Link className="workspace-home-action" href="/?view=project"><BookOpen size={19} aria-hidden />Project desk<ArrowRight size={17} aria-hidden /></Link>
      </div>
      {personal && <div className="mt-5 text-on-surface empty:hidden [&>p>a]:text-[#c2e0db]">
        <OnboardingGuide variant="home" />
      </div>}
      {personal && canChat && recent.length > 0 && <section className="mt-7" aria-labelledby="desktop-recent-title">
        <h2 id="desktop-recent-title" className="mb-2 text-sm font-medium text-[#c2e0db]">Recent work</h2>
        <div className="grid gap-2">{recent.map(session => <SessionLink key={session.id} className="workspace-home-action"
          href={`/chat?session=${encodeURIComponent(session.id)}`}>
          <MessageSquare size={17} aria-hidden /><span className="truncate">{session.title}</span><ArrowRight size={17} aria-hidden />
        </SessionLink>)}</div>
      </section>}
    </div>}
  </section>;
}
