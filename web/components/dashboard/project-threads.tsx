import { useQueryClient, type UseQueryResult } from '@tanstack/react-query';
import { ArrowRight, Check, RefreshCw } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useRef, useState } from 'react';
import { THREAD_GROUPS, type CompanionThread, type CompanionThreads } from '../../../src/shared/companion-threads';
import { openSessionsLauncher } from '@/components/desktop/launcher-navigation';
import { SessionLink, WorkspaceLink } from '@/components/desktop/session-link';
import { api } from '@/lib/api';

const time = (at: string) => new Date(at).toLocaleString([], { dateStyle: 'medium', timeStyle: 'short' });
const goalHref = (id: string) => `/companion?goal=${encodeURIComponent(id)}`;

/** The list refreshes every 30 seconds; this old, it has missed several. */
const OLD_MS = 90_000;
/** By this browser's clock: the server's may differ by more than that. */
function useOutdated({ data, dataUpdatedAt, fetchStatus, isPlaceholderData }: UseQueryResult<CompanionThreads>) {
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 15_000);
    return () => clearInterval(timer);
  }, []);
  return !!data && (fetchStatus === 'paused' || (!isPlaceholderData && now - dataUpdatedAt > OLD_MS));
}

export function ProjectThreads({ workspaceId, threads, onMore }: {
  workspaceId: string; threads: UseQueryResult<CompanionThreads>; onMore?: () => void;
}) {
  const cache = useQueryClient();
  const heading = useRef<HTMLHeadingElement>(null);
  const [pending, setPending] = useState<string | null>(null);
  const [notice, setNotice] = useState('');
  const [error, setError] = useState('');
  const { data } = threads;
  const outdated = useOutdated(threads);
  const offline = threads.fetchStatus === 'paused';

  async function markReviewed(thread: CompanionThread) {
    if (pending) return;
    setPending(thread.id); setNotice(''); setError('');
    try {
      await api.post(`/companion/threads/${encodeURIComponent(thread.id)}/reviewed`, { through: thread.finishedAt });
      await cache.invalidateQueries({ queryKey: ['companion-threads', workspaceId] });
      setNotice(`“${thread.title}” is marked as reviewed.`);
      // Its button is gone with the group; keep the keyboard in the list.
      heading.current?.focus();
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally { setPending(null); }
  }

  const row = (thread: CompanionThread) => <li key={thread.id} className="project-thread" data-group={thread.group}>
    <div className="min-w-0">
      <h4>{thread.sessionId
        ? <SessionLink href={`/chat?session=${encodeURIComponent(thread.sessionId)}`}>{thread.title}</SessionLink>
        : <WorkspaceLink href={goalHref(thread.id)} workspaceId={workspaceId}>{thread.title}</WorkspaceLink>}
        {thread.queued && <span className="project-count">Queued</span>}</h4>
      <p>{thread.activity}</p>
      <p className="project-meta">
        {thread.kind === 'goal' && <>{thread.sessionId ? <WorkspaceLink href={goalHref(thread.id)} workspaceId={workspaceId} aria-label={`Goal details: ${thread.title}`}>Goal</WorkspaceLink> : 'Goal'}{thread.sessions.length !== 1 && ` · ${thread.sessions.length || 'no'} sessions`} · </>}
        <time dateTime={thread.updatedAt}>{time(thread.updatedAt)}</time>
      </p>
    </div>
    {thread.group === 'review' && <button type="button" className="desk-secondary" disabled={pending !== null}
      aria-label={`Mark reviewed: ${thread.title}`} onClick={() => void markReviewed(thread)}><Check size={15} aria-hidden />{pending === thread.id ? 'Saving…' : 'Mark reviewed'}</button>}
  </li>;

  return <section className="project-threads" aria-label="Threads">
    <header><h2 ref={heading} tabIndex={-1}>Threads</h2>
      {data && <span>{data.total > data.threads.length ? `Showing ${data.threads.length} of ${data.total}` : data.total}</span>}</header>
    {threads.isPending && !offline && <p role="status" className="project-empty">Loading your threads…</p>}
    {(threads.isError || outdated || offline || !!data?.warnings.length) && <div role="status" className="project-note">
      <strong>{!data ? 'Your threads could not be loaded.' : threads.isError || outdated ? `This list is from ${time(data.observedAt)} and may be out of date.` : 'Some status could not be confirmed.'}</strong>
      {offline ? <p>This device is offline.</p> : threads.error && <p>{threads.error.message}</p>}
      {data?.warnings.map(warning => <p key={warning}>{warning}</p>)}
      <button type="button" className="project-link" onClick={() => void threads.refetch()}>Retry <RefreshCw size={13} aria-hidden /></button>
    </div>}
    {error && <p role="alert" className="project-error">{error}</p>}
    <p role="status" className={notice ? 'project-saved' : 'sr-only'}>{notice}</p>
    {data && !data.threads.length && <div className="project-empty"><p>No threads yet. Ask Companion for something, or start a session yourself.</p>
      <SessionLink className="project-link" href="/chat?new=1">Start a session <ArrowRight size={14} aria-hidden /></SessionLink></div>}
    {THREAD_GROUPS.map(({ key, label }) => {
      const own = data?.threads.filter(thread => thread.group === key) ?? [];
      if (!own.length) return null;
      const title = <h3>{label}<span className={`project-count${key === 'needs_you' ? ' urgent' : ''}`}>{own.length}</span></h3>;
      const list = <ul>{own.map(row)}</ul>;
      return key === 'done'
        ? <details key={key} className="project-group"><summary>{title}</summary>{list}</details>
        : <section key={key} className="project-group" aria-label={label}>{title}{list}</section>;
    })}
    {data && data.total > 0 && <footer>
      {data.total > data.threads.length && onMore && <button type="button" className="desk-secondary" disabled={threads.isFetching} onClick={onMore}>Show more threads</button>}
      <button type="button" className="project-link" onClick={openSessionsLauncher}>View all sessions <ArrowRight size={14} aria-hidden /></button>
      <Link className="project-link" href="/companion">All goals <ArrowRight size={14} aria-hidden /></Link>
    </footer>}
  </section>;
}
