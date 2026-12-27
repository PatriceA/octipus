'use client';

import { useQuery } from '@tanstack/react-query';
import { useCallback, useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { useChatMemory } from '@/components/chat/use-session-value';
import { api, ApiError } from '@/lib/api';
import { formatSize } from '@/lib/utils';
import { DeletionNews, useWorkspace, WorkspaceKept } from '@/lib/workspace-context';
import { deletionAnswerSchema, deletionsSchema, isDeleted, isWorkspaceName, workspaceDeletionSchema, type DeletionProgress, type WorkspaceDeletion } from '../../src/shared/workspace-deletion';

/** What the kinds of `counts` are called: one, and more than one. */
const DELETED: Record<string, [one: string, many: string]> = {
  chats: ['chat with its messages', 'chats with their messages'],
  runs: ['automatic run', 'automatic runs'],
  notes: ['note', 'notes'],
  documents: ['document', 'documents'],
  tasks: ['to-do', 'to-dos'],
  taskLists: ['to-do list', 'to-do lists'],
  memoryFacts: ['remembered fact', 'remembered facts'],
  artifacts: ['artifact', 'artifacts'],
  schedules: ['schedule', 'schedules'],
  pipelines: ['pipeline', 'pipelines'],
  secrets: ['saved secret', 'saved secrets'],
  mailAccounts: ['mail account set up here', 'mail accounts set up here'],
  mailMessages: ['fetched mail', 'fetched mails'],
  contacts: ['contact', 'contacts'],
  cases: ['case', 'cases'],
  records: ['record', 'records'],
  recordsElsewhere: ['record of its types that is filed elsewhere', 'records of its types that are filed elsewhere'],
  recordTypes: ['record type', 'record types'],
  repositories: ['repository in the list and its code index', 'repositories in the list and their code index'],
  environments: ['execution environment', 'execution environments'],
  companionGoals: ['Companion goal', 'Companion goals'],
  channelLinks: ['link to a channel', 'links to channels'],
  shareLinks: ['public link', 'public links'],
};

const number = (n: number) => n.toLocaleString();
const several = (n: number, one: string, many: string) => `${number(n)} ${n === 1 ? one : many}`;

function deleted({ kind, count }: WorkspaceDeletion['counts'][number]): string {
  const [one, many] = DELETED[kind] ?? [`other entry (${kind})`, `other entries (${kind})`];
  return several(count, one, many);
}

function files({ count, bytes, complete }: WorkspaceDeletion['files']): string {
  return `${complete ? '' : 'More than '}${several(count, 'file', 'files')} (${formatSize(bytes)}) that Octipus keeps for it`;
}

function staying({ kind, label = '', count = 0 }: WorkspaceDeletion['stays'][number]): string {
  switch (kind) {
    case 'global_entries': return `${several(count, 'entry that applies', 'entries that apply')} to all your workspaces`;
    case 'repository': return `Your folder ${label} and the work in it`;
    case 'branches': return 'The Git branches of its worktrees, with their commits';
    case 'shared_folder': return `The folder ${label}: work without a workspace uses it too`;
    case 'remote_files': return `Files on the other machine of the environment ${label}`;
    case 'learned': return 'What Octipus learned about you, also in its chats: facts in your profile and proposed skills';
    case 'scan_folder': return `Your files in ${label}`;
    case 'global_schedule': return `${several(count, 'schedule', 'schedules')} for all your workspaces: the next run starts a new chat in your default workspace`;
    case 'usage_history': return 'What the work here has cost, without its content: spending limits still count it';
    case 'audit_history': return 'The audit log, without the content of this workspace';
    case 'vendor_history': return 'The history that command-line agents such as Claude Code or Codex keep themselves';
    case 'worktree': return `The worktree ${label}: it holds changes nobody committed or a repository of its own`;
    case 'backups': return 'Backups made before now, until the server replaces them';
    default: return [`Other: ${kind}`, count ? number(count) : '', label].filter(Boolean).join(' ');
  }
}

function working({ chats, agents, pipelines, jobs, scans, companion }: WorkspaceDeletion['running']): string[] {
  return [
    chats && several(chats, 'chat', 'chats'),
    agents && several(agents, 'agent', 'agents'),
    pipelines && several(pipelines, 'pipeline', 'pipelines'),
    jobs && several(jobs, 'background job', 'background jobs'),
    scans && several(scans, 'folder scan', 'folder scans'),
    companion && 'the Companion',
  ].filter(words => typeof words === 'string');
}

/** Said wherever a deletion keeps failing. */
const FAILING = 'This keeps failing. The server tries again by itself, and its log says why.';

const section = 'font-semibold text-on-surface';
const list = 'mt-1 list-disc space-y-0.5 pl-5 text-on-surface-variant [overflow-wrap:anywhere]';

/** Shows what deleting `workspace` does, and does it once its name is typed. */
export function DeleteWorkspaceDialog({ workspace, onClose }: { workspace: { id: string; name: string }; onClose: () => void }) {
  const { deleteWorkspace } = useWorkspace();
  const { forget } = useChatMemory();
  const dialog = useRef<HTMLDialogElement>(null);
  const problem = useRef<HTMLParagraphElement>(null);
  const [shown, setShown] = useState<WorkspaceDeletion | null>(null);
  const [typed, setTyped] = useState('');
  /** `following`: it was agreed to before, here or in another tab. */
  const [busy, setBusy] = useState<false | 'stopping' | 'deleting' | 'following'>(false);
  /** How far it is, once the server has confirmed it. */
  const [now, setNow] = useState<DeletionProgress | null>(null);
  const [error, setError] = useState('');
  const [attempt, setAttempt] = useState(0);
  const [left] = useState(() => new AbortController());

  // The layout effect ends before the dialog leaves the page; closing it there gives the focus back.
  useLayoutEffect(() => {
    const node = dialog.current;
    node?.showModal();
    return () => node?.close();
  }, []);

  const { id, name } = workspace;
  const refused = useCallback((err: unknown) => {
    const { code, preview } = err instanceof ApiError ? err.body : {};
    if (err instanceof WorkspaceKept) {
      setTyped('');
      setShown(err.now);
      setError(err.message);
    } else if (code === 'content_changed') {
      const now = workspaceDeletionSchema.safeParse(preview);
      setTyped('');
      setError(`Nothing was deleted: the workspace has changed since this was shown. Look at the list again, it is up to date now.${
        now.success && working(now.data.running).length ? ' Work that runs in it keeps changing it: you can stop the work first.' : ''}`);
      if (now.success) setShown(now.data);
      else { setShown(null); setAttempt(n => n + 1); }
    } else if (code === 'name_mismatch') {
      setTyped('');
      setShown(null);
      setAttempt(n => n + 1);
      setError('Nothing was deleted: the workspace has another name now. Look at it again and type that name.');
    } else if (err instanceof DeletionNews) {
      setShown(null);
      setError(err.message);
    } else {
      setError(`The workspace could not be deleted: ${err instanceof Error ? err.message : 'unknown error'}`);
    }
  }, []);

  const run = useCallback(async (agreed: { digest: string; name: string; called: string } | null) => {
    setBusy(agreed ? 'deleting' : 'following');
    setNow(null);
    setError('');
    try {
      await deleteWorkspace({ id, name: agreed?.called ?? name }, agreed && { digest: agreed.digest, name: agreed.name }, left.signal, setNow);
      if (left.signal.aborted) return;
      forget(id);
      onClose();
    } catch (err) {
      console.warn('Deleting a workspace failed', err);
      refused(err);
      setBusy(false);
    }
  }, [deleteWorkspace, forget, id, left, name, onClose, refused]);

  const follow = useRef(() => {});
  useEffect(() => { follow.current = () => void run(null); });
  useEffect(() => {
    let gone = false;
    api.get<unknown>(`/me/workspaces/${id}/deletion`)
      .then(body => {
        if (gone) return;
        const answer = deletionAnswerSchema.parse(body);
        if ('state' in answer) follow.current();
        else setShown(answer);
      })
      .catch(err => {
        console.warn('Reading what a deletion does failed', err);
        if (!gone) setError(`What would be deleted could not be read: ${err instanceof ApiError ? err.message : 'the server gave no usable answer'}.`);
      });
    return () => { gone = true; };
  }, [id, attempt]);

  // What went wrong is at the top: the list it is about may have changed below it.
  useEffect(() => { if (error) problem.current?.focus(); }, [error]);

  /** A deletion goes on without the dialog. */
  function close() {
    if (busy === 'deleting' || busy === 'following') left.abort();
    onClose();
  }

  async function stopWork() {
    setBusy('stopping');
    setError('');
    setTyped('');
    try {
      const answer = deletionAnswerSchema.parse(await api.post<unknown>(`/me/workspaces/${id}/deletion/stop`));
      if ('state' in answer) return await run(null);
      setShown(answer);
      if (working(answer.running).length) setError('Some work is still running. It may need a moment longer, or new work has started.');
    } catch (err) {
      console.warn('Stopping the work of a workspace failed', err);
      setError(`The work could not be stopped: ${err instanceof Error ? err.message : 'unknown error'}`);
    }
    setBusy(false);
  }

  function submit(event: FormEvent) {
    event.preventDefault();
    if (shown && !busy && isWorkspaceName(typed, shown.name)) void run({ digest: shown.digest, name: typed, called: shown.name });
  }

  const work = shown ? working(shown.running) : [];
  return (
    <dialog
      ref={dialog}
      aria-labelledby="delete-workspace-title"
      // React's double effects close and reopen it before the event arrives.
      onClose={event => { if (!event.currentTarget.open) close(); }}
      className="m-auto max-h-[calc(100dvh-2rem)] w-[calc(100%-2rem)] max-w-lg overflow-y-auto rounded-xl border border-outline-variant bg-surface-container p-0 font-sans text-sm text-on-surface shadow-2xl backdrop:bg-black/50"
    >
      <form className="space-y-4 p-4 sm:p-5" onSubmit={submit}>
        <div className="space-y-1">
          <h2 id="delete-workspace-title" tabIndex={-1} autoFocus className="text-base font-semibold [overflow-wrap:anywhere] focus:outline-none">Delete {shown?.name ?? workspace.name}?</h2>
          <p>The workspace and everything that belongs to it alone is deleted. <strong className="font-semibold">This cannot be undone.</strong></p>
        </div>
        {error && <p ref={problem} role="alert" tabIndex={-1} className="rounded-lg bg-error-container/60 px-3 py-2 text-on-surface [overflow-wrap:anywhere] focus:outline-none">{error}</p>}
        {!shown && !error && !busy && <p role="status" className="text-on-surface-variant">Looking up what is in it…</p>}
        {shown && <>
          <section aria-labelledby="delete-workspace-gone">
            <h3 id="delete-workspace-gone" className={section}>What is deleted</h3>
            <ul className={list}>
              {shown.counts.map(entry => <li key={entry.kind}>{deleted(entry)}</li>)}
              {shown.files.count > 0 && <li>{files(shown.files)}</li>}
              <li>Uploads and tool results of its chats, also those inside your repositories, and its worktrees that hold nothing else</li>
              <li>Messages, mail and automatic runs that still arrive until it is gone</li>
              <li>Its name, settings and instructions</li>
            </ul>
          </section>
          <section aria-labelledby="delete-workspace-stays">
            <h3 id="delete-workspace-stays" className={section}>What stays</h3>
            <ul className={list}>
              <li>Every Git repository, also one in the workspace’s own folder</li>
              {!shown.files.complete && <li>Repositories that are not in this list: not every file could be looked at</li>}
              {shown.stays.map(entry => <li key={`${entry.kind} ${entry.label}`}>{staying(entry)}</li>)}
              <li>Your other workspaces and shared spaces</li>
            </ul>
          </section>
          <section aria-labelledby="delete-workspace-running">
            <h3 id="delete-workspace-running" className={section}>Running work is stopped</h3>
            <p className="mt-1 text-on-surface-variant">
              {work.length ? `Running or waiting now: ${work.join(', ')}.` : 'Nothing is running in it right now.'} Whatever still runs when you delete it is stopped first and does not continue.
            </p>
            {work.length > 0 && <button type="button" disabled={!!busy} onClick={() => void stopWork()} className="desk-secondary mt-2 disabled:cursor-not-allowed disabled:opacity-50">
              {busy === 'stopping' ? 'Stopping…' : 'Stop the work only'}
            </button>}
          </section>
          <label className="block space-y-1.5">
            <span className="block [overflow-wrap:anywhere]">To confirm, type the name of the workspace: <strong className="select-all font-semibold">{shown.name}</strong></span>
            <input
              type="text"
              value={typed}
              onChange={event => setTyped(event.target.value)}
              disabled={!!busy}
              autoComplete="off"
              autoCapitalize="off"
              spellCheck={false}
              className="block w-full rounded-lg border border-outline-variant bg-surface-container-low px-3 py-2 text-base text-on-surface sm:text-sm"
            />
          </label>
        </>}
        {(busy === 'deleting' || busy === 'following') && <p role="status" className="text-on-surface-variant">
          {busy === 'deleting' && !now ? 'The server has not confirmed this yet. If you close this, a message says how it ended.'
            : <>{busy === 'following' && 'You already agreed to this. '}Stopping its work and deleting. {now?.failing ? FAILING : 'This can take half a minute, and goes on when you close this.'}</>}
        </p>}
        <div className="flex flex-wrap justify-end gap-2">
          <button type="button" onClick={close} className="desk-secondary">{busy === 'deleting' || busy === 'following' ? 'Close' : 'Keep it'}</button>
          {!shown && error && !busy && <button type="button" onClick={() => { setError(''); setAttempt(n => n + 1); }} className="desk-primary">Try again</button>}
          {shown && <button type="submit" disabled={!!busy || !isWorkspaceName(typed, shown.name)}
            className="inline-flex items-center justify-center rounded-lg bg-error px-3.5 py-2.5 text-xs font-semibold text-on-error disabled:cursor-not-allowed disabled:opacity-50 cursor-pointer">
            {busy === 'deleting' || busy === 'following' ? 'Deleting…' : 'Delete workspace'}
          </button>}
        </div>
      </form>
    </dialog>
  );
}

/** The user's deletions that are not over, or left files behind. */
export function PendingDeletions() {
  const { followDeletion } = useWorkspace();
  const { data } = useQuery({
    queryKey: ['workspace-deletions'],
    queryFn: async () => deletionsSchema.parse(await api.get<unknown>('/me/workspaces')).deletions,
    staleTime: 0,
  });
  // Also one that was agreed to elsewhere since this page was loaded.
  useEffect(() => {
    for (const d of data ?? []) if (!isDeleted(d)) followDeletion({ id: d.workspaceId, name: d.name });
  }, [data, followDeletion]);
  const open = data?.filter(d => d.state !== 'done' || d.left.length || d.failing) ?? [];
  if (!open.length) return null;
  return (
    <ul aria-label="Deleted workspaces" className="border-t border-outline-variant/40 px-3 py-2 text-[11px] text-on-surface-variant space-y-1">
      {open.map(({ workspaceId, name, state, left, failing }) => (
        <li key={workspaceId} className="[overflow-wrap:anywhere]">
          {!isDeleted({ state }) ? `${name} is being deleted.`
            : !left.length ? `${name || 'A workspace'} was deleted. ${state === 'done' ? 'Some of its files could not be removed; the server log says why.' : 'Its files are being removed.'}`
              : <details>
                <summary className="cursor-pointer">{`${name || 'A workspace'} was deleted, but ${several(left.length, 'thing', 'things')} could not be removed${state === 'done' ? '' : ' yet'}.`}</summary>
                <ul className="mt-1 list-disc pl-4">{left.map(line => <li key={line}>{line}</li>)}</ul>
              </details>}
          {failing && state !== 'done' && ` ${FAILING}`}
        </li>
      ))}
    </ul>
  );
}
