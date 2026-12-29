'use client';

import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useState, type FormEvent } from 'react';
import { ThreadDialog } from '@/components/dashboard/thread-dialogs';
import { api } from '@/lib/api';

export interface SessionPullRequest {
  id: string;
  sessionId: string;
  repo: string;
  number: number;
  url: string;
  source: 'agent' | 'user';
  state: 'open' | 'merged' | 'closed';
  title: string | null;
  checkedAt: string | null;
  /** Why the last check failed, in the server's words. */
  checkError: string | null;
  mergeOutcome: 'settled' | 'kept' | 'earlier' | null;
}

interface SettleLogEntry {
  action: 'clean_worktrees' | 'stop_processes';
  outcome: 'done' | 'skipped' | 'failed';
  detail: string;
  at: string;
}

interface SessionPullRequestsAnswer {
  pullRequests: SessionPullRequest[];
  settleLog: SettleLogEntry[];
}

/** The row's short word for a session's pull requests. */
export function pullRequestLabel(links: readonly SessionPullRequest[]): { text: string; problem: string | null } {
  const unread = links.find(link => link.state !== 'merged' && link.checkError);
  const name = links.length === 1 ? `PR #${links[0].number}` : `${links.length} PRs`;
  if (unread) return { text: `${name} not checked`, problem: unread.checkError };
  const state = links.some(link => link.state === 'open') ? 'open'
    : links.some(link => link.state === 'merged') ? 'merged' : 'closed';
  return { text: `${name} ${state}`, problem: null };
}

function stateText(link: SessionPullRequest, kept: boolean): string {
  if (link.state === 'closed') return 'Closed without merging.';
  if (link.state === 'open') {
    return kept ? 'Open. You keep this session, so a merge does not settle it.' : 'Open. The session settles when it merges.';
  }
  if (link.mergeOutcome === 'settled') return 'Merged. The session was settled.';
  if (link.mergeOutcome === 'kept') return 'Merged. Not settled, because you keep this session.';
  if (link.mergeOutcome === 'earlier') return 'Merged.';
  return 'Merged. The session settles once no run is going and no other pull request is open.';
}

const when = (at: string) => new Date(at).toLocaleString();

export function SessionPullRequests({ sessionId, title, kept, canWrite, onClose, onChanged }: {
  sessionId: string;
  title: string;
  kept: boolean;
  canWrite: boolean;
  onClose: () => void;
  /** A link was added, checked or removed. */
  onChanged: () => void;
}) {
  const client = useQueryClient();
  const key = ['session-pull-requests', sessionId];
  const path = `/sessions/${encodeURIComponent(sessionId)}/pull-requests`;
  const query = useQuery({ queryKey: key, queryFn: () => api.get<SessionPullRequestsAnswer>(path), retry: false });
  const [url, setUrl] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');

  async function change(request: () => Promise<unknown>): Promise<boolean> {
    setBusy(true);
    setError('');
    try {
      await request();
      await client.invalidateQueries({ queryKey: key });
      onChanged();
      return true;
    } catch (problem) {
      setError(problem instanceof Error ? problem.message : 'Could not change the pull requests.');
      return false;
    } finally {
      setBusy(false);
    }
  }

  async function link(event: FormEvent) {
    event.preventDefault();
    if (await change(() => api.post(path, { url: url.trim() }))) setUrl('');
  }

  const links = query.data?.pullRequests ?? [];
  const log = query.data?.settleLog ?? [];
  return <ThreadDialog label="Pull requests" onClose={onClose}>
    <p>Pull requests of “{title}”. Octipus adds those its agents open.</p>
    {query.isPending && <p role="status" className="project-hint">Loading…</p>}
    {query.isError && <p role="alert" className="project-error">{query.error.message}</p>}
    {query.data && !links.length && <p className="project-hint">No pull request is linked.</p>}
    <ul className="my-2 grid gap-2">
      {links.map(item => <li key={item.id} className="border-b border-outline-variant/60 pb-2 text-sm">
        <a className="project-link underline" href={item.url} target="_blank" rel="noreferrer">{item.repo}#{item.number}</a>
        {item.title && <span> {item.title}</span>}
        <p className="project-hint">{stateText(item, kept)} {item.checkedAt ? `Last checked ${when(item.checkedAt)}.` : 'Not checked yet.'}</p>
        {item.checkError && item.state !== 'merged' && <p role="alert" className="project-error">Could not be checked: {item.checkError}</p>}
        {canWrite && <div className="project-actions">
          {item.state !== 'merged' && <button type="button" className="desk-secondary" disabled={busy}
            onClick={() => void change(() => api.post(path, { url: item.url }))}>Check now</button>}
          <button type="button" className="desk-secondary" disabled={busy}
            onClick={() => void change(() => api.delete(`${path}/${encodeURIComponent(item.id)}`))}>Unlink</button>
        </div>}
      </li>)}
    </ul>
    {canWrite && <form className="project-form" onSubmit={event => void link(event)}>
      <label htmlFor="pull-request-url">Link a pull request on GitHub</label>
      <input id="pull-request-url" type="url" required value={url} onChange={event => setUrl(event.target.value)}
        placeholder="https://github.com/owner/name/pull/12" />
      <div className="project-actions">
        <button type="submit" className="desk-primary" disabled={busy || !url.trim()}>{busy ? 'Checking…' : 'Link'}</button>
      </div>
    </form>}
    {error && <p role="alert" className="project-error">{error}</p>}
    {log.length > 0 && <section aria-label="Settle actions">
      <h3 className="mt-3 text-sm font-semibold">What settling did</h3>
      <ul className="project-hint">
        {log.map((entry, index) => <li key={index} className={entry.outcome === 'failed' ? 'project-error' : undefined}>
          {when(entry.at)}: {entry.detail}
        </li>)}
      </ul>
    </section>}
    <div className="project-actions">
      <button type="button" className="desk-secondary" onClick={onClose}>Close</button>
    </div>
  </ThreadDialog>;
}
