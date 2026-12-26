import { Play } from 'lucide-react';
import { useId, useRef } from 'react';
import { startedThreadSchema, type StartedThread } from '../../../src/shared/companion-threads';
import { useSessionValue } from '@/components/chat/use-session-value';
import { folderName, repoLabel, useWorkspaceProject } from '@/hooks/useWorkspaceProject';
import { api, ApiError } from '@/lib/api';
import { randomUuid } from '@/lib/random-id';
import { firstLine } from '@/lib/utils';
import { useWorkspaceId } from '@/lib/workspace-context';

const EMPTY = {
  request: '', title: '', error: '', sending: false,
  /** The chosen folder, null for none; not chosen yet, it is the default repository. */
  folder: undefined as string | null | undefined,
  /** The request key of each content whose end is not known: sending one again takes the same key. */
  keys: {} as Record<string, string>,
};

/** No answer, or a proxy's: the server may have done it. */
export const lostAnswer = (error: unknown) => !(error instanceof ApiError) || [502, 503, 504].includes(error.status);
export const REQUEST_FIELD = 'new-thread-request';

/**
 * Starts a thread without Companion. What is typed, and a request under way,
 * stay with the workspace they were made in and outlive the page.
 */
export function NewThread({ onStarted, onFailed, onClose }: {
  onStarted: (thread: StartedThread) => void;
  /** The reason is in the form, which may have been closed meanwhile. */
  onFailed: () => void;
  onClose: () => void;
}) {
  const [draft, setDraft] = useSessionValue('new-thread', null, EMPTY);
  const { sending } = draft;
  const project = useWorkspaceProject(useWorkspaceId());
  const repos = project.data?.repos ?? [];
  const folder = draft.folder === undefined ? repos.find(repo => repo.isDefault)?.rootPath ?? null : draft.folder;
  const repo = repos.find(({ rootPath }) => rootPath === folder);
  // A chosen folder stays chosen when it is taken off the setup meanwhile.
  const offered = repos.length > 0 || folder !== null;
  const note = useId();
  const busy = useRef(false);
  const request = draft.request.trim();
  const suggested = firstLine(request);

  async function start() {
    if (!request || sending || busy.current || !project.data) return;
    busy.current = true;
    const body = { title: draft.title.trim() || suggested, request, ...(offered ? { projectPath: folder } : {}) };
    const content = JSON.stringify(body);
    const forget = ({ [content]: _done, ...keys }: Record<string, string>) => keys;
    const send = async (requestKey: string) => {
      // Chosen from here on, so that another default does not turn a retry into a second thread.
      setDraft(current => ({ ...current, ...(offered ? { folder } : {}), error: '', sending: true, keys: { ...current.keys, [content]: requestKey } }));
      return startedThreadSchema.parse(await api.post('/companion/threads', { ...body, requestKey }));
    };
    try {
      let thread = await send(draft.keys[content] ?? randomUuid());
      // The earlier try did start one, and it has ended since: this is a new request.
      if (thread.state === 'completed' || thread.state === 'cancelled') thread = await send(randomUuid());
      // Settled: the same words are a new thread from here on.
      setDraft(({ keys }) => ({ ...EMPTY, keys: forget(keys) }));
      onStarted(thread);
    } catch (reason) {
      // A key the server refuses stays refused; the next try needs another.
      const refused = reason instanceof ApiError && reason.status === 409;
      setDraft(current => ({ ...current, sending: false, keys: refused ? forget(current.keys) : current.keys, error: lostAnswer(reason)
        ? 'The connection was lost. The thread may have started. Sending the same text again does not start it twice.'
        : reason instanceof Error ? reason.message : String(reason) }));
      onFailed();
    } finally { busy.current = false; }
  }

  return <form id="new-thread" aria-label="New thread" className="project-form" onSubmit={event => { event.preventDefault(); void start(); }}
    onKeyDown={event => { if (event.key === 'Escape' && !event.nativeEvent.isComposing) { event.preventDefault(); onClose(); } }}>
    <label htmlFor={REQUEST_FIELD}>What should be done?</label>
    <textarea id={REQUEST_FIELD} rows={3} required maxLength={20_000} readOnly={sending} value={draft.request}
      onChange={event => { const { value } = event.target; setDraft(current => ({ ...current, request: value, error: '' })); }} />
    <label htmlFor="new-thread-title">Title <span>(optional)</span></label>
    <input id="new-thread-title" maxLength={200} readOnly={sending} value={draft.title} placeholder={suggested || 'The first line'}
      onChange={event => { const { value } = event.target; setDraft(current => ({ ...current, title: value, error: '' })); }} />
    {project.isPending && <p role="status" className="project-hint">Loading the project folders…</p>}
    {project.isError && !project.data && <div role="alert" className="project-error">The project folders could not be loaded. {project.error.message}{' '}
      <button type="button" className="project-link" onClick={() => void project.refetch()}>Retry</button></div>}
    {offered && <>
      <label htmlFor="new-thread-folder">Project folder</label>
      <select id="new-thread-folder" disabled={sending} aria-describedby={note} value={folder ?? ''}
        onChange={event => { const { value } = event.target; setDraft(current => ({ ...current, folder: value || null, error: '' })); }}>
        {repos.map(item => <option key={item.rootPath} value={item.rootPath} disabled={!item.available && item.rootPath !== folder}>
          {repoLabel(item, repos)}{item.isDefault && ' · default'}{!item.available && ' · not available'}</option>)}
        {folder !== null && !repo && <option value={folder}>{folderName(folder)} · not in the workspace setup</option>}
        <option value="">No project folder</option>
      </select>
      <p id={note} className={repo && !repo.available ? 'project-error' : 'project-hint'}>{repo && !repo.available
        ? `This folder is not available${repo.reason ? `: ${repo.reason}` : ''}. Choose another one.` : folder ?? 'The thread works without a project folder.'}</p>
    </>}
    {draft.error && <p role="alert" className="project-error">{draft.error}</p>}
    <div className="project-actions">
      <button type="button" className="desk-secondary" onClick={onClose}>Close</button>
      <button type="submit" className="desk-primary" disabled={!request || sending || !project.data}><Play size={16} aria-hidden />{sending ? 'Starting…' : 'Start thread'}</button>
    </div>
  </form>;
}
