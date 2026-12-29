import { useQueryClient } from '@tanstack/react-query';
import { ArrowLeft, RefreshCw, Save } from 'lucide-react';
import Link from 'next/link';
import { useEffect, useRef, useState, type SetStateAction } from 'react';
import { flushSync } from 'react-dom';
import {
  unsavedParts, WORKSPACE_PROJECT_LIMITS, workspaceProjectDraftSchema, workspaceProjectSchema, workspaceProjectUpdate,
  type WorkspaceProject, type WorkspaceProjectDraft,
} from '../../../src/shared/workspace-project';
import { useSessionValue } from '@/components/chat/use-session-value';
import { PageHeader } from '@/components/ui/page-header';
import { projectPath, projectQuery, useWorkspaceProject } from '@/hooks/useWorkspaceProject';
import { api, ApiError } from '@/lib/api';
import { ThreadDialog } from './thread-dialogs';
import { modelUse, WorkspaceModels } from './workspace-models';
import { WorkspaceRepos } from './workspace-repos';
import { WorkspaceSettleActions } from './workspace-settle-actions';
import './project-home.css';

const IDLE = { saving: false, error: '' };
const count = (value: number) => value.toLocaleString('en');

function readDraft(text: string): WorkspaceProjectDraft | null {
  if (!text) return null;
  try {
    return workspaceProjectDraftSchema.parse(JSON.parse(text));
  } catch (error) {
    console.warn('An unsaved workspace setup on this device could not be read', error);
    return null;
  }
}

/** The unsaved edits. They stay with their workspace and on this device, also after a reload. */
function useDraft() {
  const [text, setText] = useSessionValue('workspace-setup', null, '');
  const setDraft = (action: SetStateAction<WorkspaceProjectDraft | null>) => setText(current => {
    const next = typeof action === 'function' ? action(readDraft(current)) : action;
    return next ? JSON.stringify(next) : '';
  });
  return [readDraft(text), setDraft] as const;
}

/** The standing instructions, repositories and models of one of the user's own workspaces. */
export function WorkspaceSetup({ workspaceId, name }: { workspaceId: string; name: string }) {
  const cache = useQueryClient();
  const query = useWorkspaceProject(workspaceId);
  const project = query.data;
  const [draft, setDraft] = useDraft();
  // Not this page's own state: a save goes on when the page or the workspace is left.
  const [{ saving, error }, setSave] = useSessionValue('workspace-setup-save', null, IDLE);
  const [notice, setNotice] = useState('');
  const [discarding, setDiscarding] = useState(false);
  const root = useRef<HTMLDivElement>(null);
  const field = useRef<HTMLTextAreaElement>(null);
  const saveButton = useRef<HTMLButtonElement>(null);
  const status = useRef<HTMLParagraphElement>(null);
  const changed = useRef<HTMLHeadingElement>(null);

  const unsaved = project ? unsavedParts(draft, project) : null;
  /** Somebody saved another version since these edits were made. */
  const conflict = !!project && !!unsaved && !saving && project.revision !== unsaved.revision;
  const instructions = unsaved?.instructions ?? project?.instructions ?? '';
  const repos = unsaved?.repos ?? project?.repos ?? [];
  const models = unsaved?.models ?? project?.models ?? [];
  // As the server counts them.
  const { length } = instructions;
  const over = length - WORKSPACE_PROJECT_LIMITS.instructions;

  const stale = !!draft && !!project && !unsaved && !saving;
  useEffect(() => {
    if (stale) setDraft(null);
  });

  function edit(revision: number, part: Omit<WorkspaceProjectDraft, 'revision'>) {
    setNotice('');
    setSave(current => current.error ? { ...current, error: '' } : current);
    setDraft(current => ({ ...(current ?? { revision }), ...part }));
  }

  /** The control that was used is disabled or gone; the keyboard goes on at `target`, unless it is busy elsewhere. */
  function focus(target: { current: HTMLElement | null }) {
    const at = document.activeElement;
    if (!at || at === document.body || (root.current?.contains(at) && !at.matches('input, textarea, select'))) target.current?.focus();
  }

  /** `now` is what the server has: what was sent is saved, what was typed since is not. */
  async function settle(sent: WorkspaceProjectDraft, now: WorkspaceProject) {
    cache.setQueryData(projectQuery(workspaceId).queryKey, now);
    // The query tells the page in the next task; before that, the old text would show for a moment.
    await new Promise(resolve => setTimeout(resolve));
    setDraft(current => unsavedParts(current && {
      revision: now.revision,
      instructions: current.instructions === sent.instructions ? undefined : current.instructions,
      repos: JSON.stringify(current.repos) === JSON.stringify(sent.repos) ? undefined : current.repos,
      models: JSON.stringify(current.models) === JSON.stringify(sent.models) ? undefined : current.models,
    }, now));
  }

  async function save() {
    if (!unsaved || conflict || saving || over > 0) return;
    const sent = unsaved;
    setNotice('');
    setSave({ saving: true, error: '' });
    let problem = '';
    let elsewhere = false;
    try {
      await settle(sent, workspaceProjectSchema.parse(await api.put(projectPath(workspaceId), workspaceProjectUpdate(sent))));
    } catch (reason) {
      problem = reason instanceof Error ? reason.message : String(reason);
      if (reason instanceof ApiError && reason.status === 409) {
        try {
          const now = await cache.fetchQuery(projectQuery(workspaceId));
          if (!unsavedParts(sent, now)) {
            // The first answer was lost and the request went out again: it is saved.
            await settle(sent, now);
            problem = '';
          } else if (now.revision !== sent.revision) {
            elsewhere = true;
            problem = '';
          }
        } catch (unread) {
          problem += ` The new version could not be loaded: ${unread instanceof Error ? unread.message : String(unread)}`;
        }
      } else if (!(reason instanceof ApiError)) problem = `The connection was lost, so this may not be saved. Your text is still here. ${problem}`;
    }
    flushSync(() => {
      setSave({ saving: false, error: problem });
      if (!problem && !elsewhere) setNotice([
        'Saved.',
        (sent.instructions !== undefined || sent.repos) && 'New conversations use it.',
        sent.models && 'The models apply from the next message.',
      ].filter(Boolean).join(' '));
    });
    focus(problem ? saveButton : elsewhere ? changed : status);
  }

  function loadNew() {
    flushSync(() => { setDraft(null); setSave(IDLE); setNotice('This is the new version.'); });
    field.current?.focus();
  }
  function keepMine(revision: number) {
    flushSync(() => {
      setDraft(current => current && { ...current, revision });
      setSave(IDLE);
      setNotice('Your version is kept, but not saved yet. Save replaces the other one.');
    });
    saveButton.current?.focus();
  }

  return <div ref={root} className="project-home workspace-setup">
    <PageHeader title="Workspace setup" description={`For ${name}. Instructions and repositories apply to new conversations, models from the next message.`}
      actions={<Link className="desk-secondary" href="/?view=project"><ArrowLeft size={16} aria-hidden />Project home</Link>} />
    {!project && (query.isError
      ? <div role="alert" className="project-note"><strong>The setup could not be loaded.</strong><p>{query.error.message}</p>
        <button type="button" className="project-link" onClick={() => void query.refetch()}>Retry <RefreshCw size={13} aria-hidden /></button></div>
      : <p role="status" className="project-empty">Loading the setup…</p>)}
    {project && <>
      {conflict && <section role="alert" aria-labelledby="setup-changed" className="project-note setup-conflict">
        <h2 id="setup-changed" ref={changed} tabIndex={-1}>This setup was changed elsewhere</h2>
        <p>Your changes are not saved. They are still below. Choose which version to use.</p>
        <details><summary>Show the other version</summary>
          {unsaved.instructions !== undefined && <><h3>Instructions</h3><pre tabIndex={0} aria-label="Instructions saved elsewhere">{project.instructions || 'No instructions.'}</pre></>}
          {unsaved.repos && <><h3>Repositories</h3>{project.repos.length
            ? <ul>{project.repos.map(repo => <li key={repo.rootPath}>{repo.rootPath}{repo.baseBranch && `, branch ${repo.baseBranch}`}{repo.isDefault && ', default'}</li>)}</ul>
            : <p>No repositories.</p>}</>}
          {unsaved.models && <><h3>Models</h3>{project.models.length
            ? <ul>{project.models.map(model => <li key={modelUse(model)}>{modelUse(model)}: {model.modelName}</li>)}</ul>
            : <p>The general settings.</p>}</>}
        </details>
        <div className="project-actions">
          <button type="button" className="desk-secondary" onClick={loadNew}>Drop mine and load the other</button>
          <button type="button" className="desk-primary" onClick={() => keepMine(project.revision)}>Keep mine</button>
        </div>
      </section>}
      <section className="setup-card project-form" aria-labelledby="setup-instructions-title">
        <h2 id="setup-instructions-title"><label htmlFor="setup-instructions">Instructions</label></h2>
        <p id="setup-instructions-hint" className="project-hint">What every agent in this workspace should know: goals, rules, how to build and test. They do not give any permission.</p>
        <textarea ref={field} id="setup-instructions" rows={12} value={instructions} aria-invalid={over > 0 || undefined}
          aria-describedby="setup-instructions-hint setup-instructions-count"
          onChange={event => edit(project.revision, { instructions: event.target.value })} />
        <p id="setup-instructions-count" className={over > 0 ? 'project-error' : 'project-hint'}>{count(length)} of {count(WORKSPACE_PROJECT_LIMITS.instructions)} characters</p>
        {over > 0 && <p role="alert" className="project-error">Too long by {over === 1 ? '1 character' : `${count(over)} characters`}. Shorten it to save.</p>}
      </section>
      <WorkspaceRepos workspaceId={workspaceId} repos={repos} onChange={next => edit(project.revision, { repos: next })} />
      <WorkspaceModels workspaceId={workspaceId} models={models} onChange={next => edit(project.revision, { models: next })} />
      <WorkspaceSettleActions workspaceId={workspaceId} />
      <footer className="setup-save">
        {error && <p role="alert" className="project-error">{error}</p>}
        <p ref={status} role="status" tabIndex={-1} className="project-hint">{notice || (unsaved && !saving ? 'Unsaved changes. They are kept on this device until you save.' : '')}</p>
        <div className="project-actions">
          {unsaved && !conflict && <button type="button" className="desk-secondary" disabled={saving} onClick={() => setDiscarding(true)}>Discard changes</button>}
          <button ref={saveButton} type="button" className="desk-primary" disabled={!unsaved || conflict || saving || over > 0} onClick={() => void save()}>
            <Save size={16} aria-hidden />{saving ? 'Saving…' : 'Save'}</button>
        </div>
      </footer>
    </>}
    {discarding && <ThreadDialog label="Discard your changes?" onClose={() => setDiscarding(false)}>
      <p>What you changed here since the last save is lost.</p>
      <div className="project-actions">
        <button type="button" className="desk-secondary" onClick={() => setDiscarding(false)}>Keep editing</button>
        <button type="button" className="desk-primary" onClick={() => {
          flushSync(() => { setDiscarding(false); setDraft(null); setSave(IDLE); setNotice('Your changes are discarded.'); });
          field.current?.focus();
        }}>Discard changes</button>
      </div>
    </ThreadDialog>}
  </div>;
}
