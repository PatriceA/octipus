import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowRight, BookOpen, MessageSquare, Plus, Sun, CircleAlert, Code2 } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useRef, useState } from 'react';
import { useTheme } from '@/lib/theme';
import { useNeedsYou } from '@/lib/needs-you';
import { createSession } from '@/components/chat/create-session';
import { launcherSessionsKey } from './launcher-sessions';
import { useDesktopPanes } from './panes';
import { SessionLink } from './session-link';
import { openSessionsLauncher } from './launcher-navigation';
import { DailyBrief } from '@/components/dashboard/daily-brief';
import { useSessionValue } from '@/components/chat/use-session-value';
import { OnboardingGuide } from '@/components/onboarding/onboarding-guide';
import { browserTimezone, type Todo } from '@/components/todos/model';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { useWorkspaceProject } from '@/hooks/useWorkspaceProject';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { usePageOn } from '@/lib/modules';
import { onboardingQuery, workspaceChatModel } from '@/lib/onboarding';
import { useWorkspace } from '@/lib/workspace-context';
import { todayParts } from '../../../src/shared/tasks/smart-lists';
import { workspaceDeskSchema } from '../../../src/shared/workspace-desk';

export function DesktopHome() {
  const { design } = useTheme();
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
  const heading = useRef<HTMLHeadingElement>(null);
  const memberHome = personal && user?.isAdmin === false;
  const memberSetup = useQuery({ ...onboardingQuery, enabled: memberHome && !empty, staleTime: 0 });
  const project = useWorkspaceProject(memberHome && !empty ? activeWorkspace.id : null);
  const override = project.isSuccess ? workspaceChatModel(project.data) : undefined;
  const memberChat = project.isSuccess ? override?.available ?? (memberSetup.isSuccess ? memberSetup.data.models.chatAssigned : undefined) : undefined;
  const canStart = canChat && access.canWrite && (!memberHome || memberChat !== false);
  const guidePrimary = memberHome && !canStart && !pendingDraft;

  const attention = useNeedsYou(canSeeToday && !empty);
  const waiting = attention.data?.items.length ?? 0;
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
    .filter(session => session.id !== pendingDraft && session.id !== companion.data?.supervisorSessionId)
    .sort((a, b) => Date.parse(b.updatedAt) - Date.parse(a.updatedAt)).slice(0, 1);

  return <section className="workspace-home" aria-label="Desktop">
    <button className="workspace-home-toggle" type="button" onClick={() => setEmpty(value => !value)}>
      {empty ? 'Show workspace' : design === 'ocean' ? 'Show empty ocean' : design === 'basic' ? 'Hide workspace' : 'Show wallpaper'}
    </button>
    {!empty && <div className="workspace-home-content">
      <p className="workspace-date">
        {now.toLocaleDateString(undefined, { weekday: 'long', month: 'long', day: 'numeric' })}
      </p>
      <h1 ref={heading} tabIndex={-1}>{greeting}{user?.username && `, ${user.username}`}</h1>
      <div className="grid gap-2">
        {canSeeToday && waiting > 0 && <Link className="workspace-home-action" href="/today">
          <CircleAlert size={19} aria-hidden />Needs you across workspaces ({waiting})<ArrowRight size={17} aria-hidden />
        </Link>}
        {(canStart || (canChat && access.canWrite && pendingDraft)) && (pendingDraft
          ? <SessionLink className="workspace-home-action primary" href={`/chat?session=${encodeURIComponent(pendingDraft)}`}>
            <MessageSquare size={19} aria-hidden />Continue your draft<ArrowRight size={17} aria-hidden />
          </SessionLink>
          : <StartChat key={activeWorkspace.id} workspaceId={activeWorkspace.id} />)}
        {personal && <Link className={guidePrimary ? 'workspace-home-action primary' : 'flex min-h-11 w-fit items-center gap-2 text-sm text-[color:var(--home-detail,#c2e0db)] hover:underline'} href="/onboarding">
          <BookOpen size={16} aria-hidden />
          {user?.isAdmin ? 'Setup guide' : guidePrimary && !memberSetup.isPending ? 'Get help starting a chat' : 'Getting started'}
          {guidePrimary && <ArrowRight size={17} aria-hidden />}
        </Link>}
        <DailyBrief />
        {recent.map(session => <SessionLink key={session.id} className="workspace-home-action"
          href={`/chat?session=${encodeURIComponent(session.id)}`}>
          <MessageSquare size={19} aria-hidden /><span className="truncate">Resume {session.title}</span><ArrowRight size={17} aria-hidden />
        </SessionLink>)}
        {canSeeToday && <Link className="workspace-home-action" href="/today">
          <Sun size={19} aria-hidden />Today
          {remaining !== undefined && <span className="text-sm text-[color:var(--home-detail,#c2e0db)]">{remaining} {remaining === 1 ? 'to-do' : 'to-dos'} left</span>}
          <ArrowRight size={17} aria-hidden />
        </Link>}
        {remote && pageOn('/rooms') && <Link className="workspace-home-action" href="/rooms">
          <MessageSquare size={19} aria-hidden />Rooms<ArrowRight size={17} aria-hidden />
        </Link>}
      </div>
      <div className="workspace-home-links">
        {canStart && !pendingDraft && <SessionLink href="/chat?new=1">
          <Code2 size={15} aria-hidden />Development options
        </SessionLink>}
        {canChat && <button type="button" onClick={openSessionsLauncher}>
          <MessageSquare size={15} aria-hidden />Browse sessions
        </button>}
        <Link href="/?view=project"><BookOpen size={15} aria-hidden />Project home</Link>
      </div>
      {personal && user?.isAdmin && <div className="mt-5 text-on-surface empty:hidden">
        <OnboardingGuide variant="home" onDismissed={() => heading.current?.focus()} />
      </div>}
    </div>}
  </section>;
}

/** Only a click can create a conversation. A copied URL cannot start one. */
function StartChat({ workspaceId }: { workspaceId: string }) {
  const desktop = useDesktopPanes();
  const client = useQueryClient();
  const [, setPendingDraft] = useSessionValue<string | null>('pending-draft', null, null);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const present = useRef(true);
  useEffect(() => {
    present.current = true;
    return () => { present.current = false; };
  }, []);

  async function start() {
    if (!desktop || busy || workspaceId !== api.getWorkspaceId()) return;
    setBusy(true);
    setFailed(false);
    try {
      const session = await createSession({ devMode: false });
      if (!session.id) throw new Error('Missing chat');
      void client.invalidateQueries({ queryKey: launcherSessionsKey(workspaceId) });
      if (!present.current || workspaceId !== api.getWorkspaceId()) return;
      setPendingDraft(session.id);
      desktop.openSession(`/chat?session=${encodeURIComponent(session.id)}`);
    } catch {
      setFailed(true);
    } finally {
      setBusy(false);
    }
  }

  return <>
    <button type="button" className="workspace-home-action primary" disabled={busy || !desktop} onClick={() => void start()}>
      <Plus size={19} aria-hidden />{busy ? 'Opening chat…' : 'Start a chat'}<ArrowRight size={17} aria-hidden />
    </button>
    {failed && <p role="alert">Couldn’t open the chat. Check your connection and browse sessions before trying again.</p>}
  </>;
}
