import { useQuery } from '@tanstack/react-query';
import { ArrowRight, SlidersHorizontal } from 'lucide-react';
import Link from 'next/link';
import { useState, useSyncExternalStore, type KeyboardEvent, type ReactNode } from 'react';
import { companionThreadsSchema, THREADS_LIMIT } from '../../../src/shared/companion-threads';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { useWorkspace } from '@/lib/workspace-context';
import { ProjectConversation } from './project-conversation';
import { ProjectThreads } from './project-threads';
import './project-home.css';

const phone = '(max-width: 900px)';
const watchPhone = (changed: () => void) => {
  const media = window.matchMedia(phone);
  media.addEventListener('change', changed);
  return () => media.removeEventListener('change', changed);
};

export function ProjectHome() {
  const { activeWorkspace } = useWorkspace();
  if (activeWorkspace?.kind === 'personal') return <Home key={activeWorkspace.id} workspaceId={activeWorkspace.id} name={activeWorkspace.name} />;
  return <div className="project-home"><PageHeader title={activeWorkspace?.name ?? 'Workspace'} description="Your shared work stays in this workspace." />
    <section className="desk-context"><h2>Work together</h2><p>Open a shared room or review this workspace’s to-dos.</p>
      <div className="flex gap-3 mt-4"><Link className="desk-primary" href="/rooms">Open rooms <ArrowRight size={16} aria-hidden /></Link><Link className="desk-secondary" href="/tasks">To-dos</Link></div>
    </section></div>;
}

/** The Companion conversation next to the threads; on a phone, two tabs. */
function Home({ workspaceId, name }: { workspaceId: string; name: string }) {
  const tabbed = useSyncExternalStore(watchPhone, () => window.matchMedia(phone).matches);
  const [tab, setTab] = useState<'companion' | 'threads'>('companion');
  const [limit, setLimit] = useState<number>(THREADS_LIMIT.default);
  const threads = useQuery({
    queryKey: ['companion-threads', workspaceId, limit],
    queryFn: async () => companionThreadsSchema.parse(await api.get(`/companion/threads?limit=${limit}`)),
    placeholderData: previous => previous,
    refetchInterval: 30_000,
    refetchOnMount: 'always',
    retry: false,
  });
  const waiting = threads.data?.threads.filter(thread => thread.group === 'needs_you').length ?? 0;
  const tabs = [
    { key: 'companion', label: 'Companion' },
    { key: 'threads', label: 'Threads' },
  ] as const;

  function move(event: KeyboardEvent<HTMLDivElement>) {
    const next = { ArrowLeft: 'companion', Home: 'companion', ArrowRight: 'threads', End: 'threads' } as const;
    const target = next[event.key as keyof typeof next];
    if (!target) return;
    event.preventDefault();
    setTab(target);
    document.getElementById(`project-tab-${target}`)?.focus();
  }
  const panel = (key: 'companion' | 'threads', children: ReactNode) => <div id={`project-panel-${key}`} className="project-panel"
    {...(tabbed ? { role: 'tabpanel', 'aria-labelledby': `project-tab-${key}`, hidden: tab !== key } : {})}>{children}</div>;

  return <div className="project-home">
    <PageHeader title={name} actions={<Link className="desk-secondary" href="/workspace-setup"><SlidersHorizontal size={16} aria-hidden />Workspace setup</Link>} />
    {tabbed && <div role="tablist" aria-label="Project home" className="project-tabs" onKeyDown={move}>
      {tabs.map(({ key, label }) => <button key={key} id={`project-tab-${key}`} type="button" role="tab" aria-selected={tab === key}
        aria-controls={`project-panel-${key}`} tabIndex={tab === key ? 0 : -1} onClick={() => setTab(key)}>
        {label}{key === 'threads' && waiting > 0 && <span className="project-count urgent">{waiting}<span className="sr-only"> need you</span></span>}
      </button>)}
    </div>}
    <div className="project-layout">
      {panel('companion', <ProjectConversation workspaceId={workspaceId} shown={!tabbed || tab === 'companion'} />)}
      {panel('threads', <ProjectThreads workspaceId={workspaceId} threads={threads} onMore={limit < THREADS_LIMIT.max ? () => setLimit(THREADS_LIMIT.max) : undefined} />)}
    </div>
    <nav aria-label="More in this workspace" className="project-links">
      <Link href="/tasks">To-dos</Link><Link href="/companion">Goals &amp; reports</Link><Link href="/skills?show=here">Skills</Link><Link href="/agents">Activity &amp; system details</Link><Link href="/settings?tab=usage">Usage &amp; budgets</Link>
    </nav>
  </div>;
}
