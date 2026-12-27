import { useQueryClient, type UseQueryResult } from '@tanstack/react-query';
import { ArrowRight, Check, Plus, RefreshCw } from 'lucide-react';
import Link from 'next/link';
import { flushSync } from 'react-dom';
import { useEffect, useRef, useState, type ReactNode } from 'react';
import { THREAD_GROUPS, type CompanionThread, type CompanionThreads } from '../../../src/shared/companion-threads';
import { openSessionsLauncher } from '@/components/desktop/launcher-navigation';
import { SessionLink, WorkspaceLink } from '@/components/desktop/session-link';
import { useSessionValue } from '@/components/chat/use-session-value';
import { api } from '@/lib/api';
import { lostAnswer, NewThread, REQUEST_FIELD } from './new-thread';
import { CancelThread, PromoteThread } from './thread-dialogs';
import { ThreadMenu } from './thread-menu';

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
  const [notice, setNotice] = useState<ReactNode>('');
  const [error, setError] = useState('');
  const [starting, setStarting] = useSessionValue('new-thread-open', null, false);
  const [asking, setAsking] = useState<{ about: 'cancel' | 'promote'; thread: CompanionThread } | null>(null);
  const section = useRef<HTMLElement>(null);
  const newThread = useRef<HTMLButtonElement>(null);
  const { data } = threads;
  const outdated = useOutdated(threads);
  const offline = threads.fetchStatus === 'paused';

  /** The control that was used is gone; keep the keyboard here, unless it is busy elsewhere. */
  function focus(target: HTMLElement | null) {
    const at = document.activeElement;
    if (!at || at === document.body || section.current?.contains(at)) target?.focus();
  }
  async function refresh() {
    void cache.invalidateQueries({ queryKey: ['needs-you'] });
    void cache.invalidateQueries({ queryKey: ['workspace-overview'] });
    void cache.invalidateQueries({ queryKey: ['companion', workspaceId] });
    await cache.invalidateQueries({ queryKey: ['companion-threads', workspaceId] });
  }

  /** Changes a thread and refreshes the list, also when the server refuses: what it showed was old. Answers with the reason. */
  async function change(thread: CompanionThread, action: 'reviewed' | 'done' | 'cancel' | 'promote', body: object, done: string) {
    if (pending) return;
    setPending(thread.id); setNotice(''); setError('');
    try {
      await api.post(`/companion/threads/${encodeURIComponent(thread.id)}/${action}`, body);
      await refresh();
      setNotice(done);
      focus(heading.current);
    } catch (reason) {
      void refresh();
      return lostAnswer(reason) ? 'The connection was lost, so this may have been done. The list shows how the thread is now.' : reason instanceof Error ? reason.message : String(reason);
    } finally { setPending(null); }
  }
  async function act(...what: Parameters<typeof change>) {
    const problem = await change(...what);
    if (!problem) return;
    setError(problem);
    // The reason is shown at the top of the list.
    focus(heading.current);
  }
  const markReviewed = (thread: CompanionThread) => act(thread, 'reviewed', { through: thread.finishedAt }, `“${thread.title}” is marked as reviewed.`);
  const markDone = (thread: CompanionThread) => act(thread, 'done', { through: thread.finishedAt }, `“${thread.title}” is done.`);
  const cancel = (thread: CompanionThread) => act(thread, 'cancel', {}, `“${thread.title}” is cancelled.`);

  /** At once: a frame later, the user may be typing the title already. */
  const focusForm = () => document.getElementById(REQUEST_FIELD)?.focus();
  function openForm() {
    flushSync(() => { setStarting(true); setNotice(''); });
    focusForm();
  }
  /** Whether nothing but the form had the keyboard: its button is disabled or gone once it is used. */
  function formHadFocus() {
    const at = document.activeElement;
    return !at || at === document.body || at === newThread.current || !!at.closest('#new-thread');
  }
  function closeForm() {
    setStarting(false);
    newThread.current?.focus();
  }

  /** Only a light thread is its owner's to close: a goal ends with its evidence, a chat in its session. */
  const actions = (thread: CompanionThread) => [
    ...(thread.group === 'working' ? [] : [{ label: 'Mark as done', run: () => void markDone(thread) }]),
    { label: 'Turn into a goal…', run: () => setAsking({ about: 'promote', thread }) },
    // Something may be under way behind a question too.
    thread.group === 'working' || thread.group === 'needs_you'
      ? { label: 'Cancel thread…', run: () => setAsking({ about: 'cancel', thread }) }
      : { label: 'Cancel thread', run: () => void cancel(thread) },
  ];

  const row = (thread: CompanionThread) => <li key={thread.id} className="project-thread" data-group={thread.group}>
    <div className="min-w-0">
      <h4>{thread.sessionId
        ? <SessionLink href={`/chat?session=${encodeURIComponent(thread.sessionId)}`}>{thread.title}</SessionLink>
        : <WorkspaceLink href={goalHref(thread.id)} workspaceId={workspaceId}>{thread.title}</WorkspaceLink>}
        {thread.queued && <span className="project-count">Queued</span>}</h4>
      <p>{thread.activity}</p>
      <p className="project-meta">
        {thread.kind === 'thread' && thread.sessionId && <><WorkspaceLink href={goalHref(thread.id)} workspaceId={workspaceId} aria-label={`Thread details: ${thread.title}`}>Details</WorkspaceLink> · </>}
        {thread.kind === 'goal' && <>{thread.sessionId ? <WorkspaceLink href={goalHref(thread.id)} workspaceId={workspaceId} aria-label={`Goal details: ${thread.title}`}>Goal</WorkspaceLink> : 'Goal'}{thread.sessions.length !== 1 && ` · ${thread.sessions.length || 'no'} sessions`} · </>}
        <time dateTime={thread.updatedAt}>{time(thread.updatedAt)}</time>
      </p>
    </div>
    {thread.group === 'review' && <button type="button" className="desk-secondary" disabled={pending !== null}
      aria-label={`Mark reviewed: ${thread.title}`} onClick={() => void markReviewed(thread)}><Check size={15} aria-hidden />{pending === thread.id ? 'Saving…' : 'Mark reviewed'}</button>}
    {thread.kind === 'thread' && thread.group !== 'done' && <ThreadMenu title={thread.title} disabled={pending !== null} items={actions(thread)} />}
  </li>;

  return <section ref={section} className="project-threads" aria-label="Threads">
    <header><h2 ref={heading} tabIndex={-1}>Threads</h2>
      {data && <span>{data.total > data.threads.length ? `Showing ${data.threads.length} of ${data.total}` : data.total}</span>}
      <button ref={newThread} type="button" className="desk-secondary" aria-expanded={starting} aria-controls={starting ? 'new-thread' : undefined}
        onClick={starting ? closeForm : openForm}><Plus size={16} aria-hidden />New thread</button></header>
    {starting && <NewThread onClose={closeForm} onStarted={thread => {
      const mine = formHadFocus();
      setStarting(false); setError('');
      setNotice(<>“{thread.title}” is started. <SessionLink href={`/chat?session=${encodeURIComponent(thread.sessionId)}`}>Open it</SessionLink></>);
      if (mine) newThread.current?.focus();
      void refresh();
    }} onFailed={() => {
      flushSync(() => setStarting(true));
      // Not for a page or workspace that was left, nor while the user types a title.
      if (section.current && formHadFocus() && !document.activeElement?.matches('input, textarea')) focusForm();
    }} />}
    {threads.isPending && !offline && <p role="status" className="project-empty">Loading your threads…</p>}
    {(threads.isError || outdated || offline || !!data?.warnings.length) && <div role="status" className="project-note">
      <strong>{!data ? 'Your threads could not be loaded.' : threads.isError || outdated ? `This list is from ${time(data.observedAt)} and may be out of date.` : 'Some status could not be confirmed.'}</strong>
      {offline ? <p>This device is offline.</p> : threads.error && <p>{threads.error.message}</p>}
      {data?.warnings.map(warning => <p key={warning}>{warning}</p>)}
      <button type="button" className="project-link" onClick={() => void threads.refetch()}>Retry <RefreshCw size={13} aria-hidden /></button>
    </div>}
    {error && <p role="alert" className="project-error">{error}</p>}
    <p role="status" className={notice ? 'project-saved' : 'sr-only'}>{notice}</p>
    {data && !data.threads.length && <div className="project-empty"><p>No threads yet. Start one, ask Companion for something, or open a session yourself.</p>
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
    {asking?.about === 'cancel' && <CancelThread thread={asking.thread} onClose={() => setAsking(null)} onCancel={() => void cancel(asking.thread)} />}
    {asking?.about === 'promote' && <PromoteThread thread={asking.thread} onClose={() => setAsking(null)} onLateError={setError}
      onPromoted={() => { flushSync(() => setAsking(null)); focus(heading.current); }}
      onPromote={goal => change(asking.thread, 'promote', goal, `“${asking.thread.title}” is a goal now.`)} />}
  </section>;
}
