import { useQuery } from '@tanstack/react-query';
import { FolderGit2, Plus, Trash2 } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import { z } from 'zod';
import { WORKSPACE_PROJECT_LIMITS, type WorkspaceRepo } from '../../../src/shared/workspace-project';
import { folderName, repoLabel } from '@/hooks/useWorkspaceProject';
import { api } from '@/lib/api';

const registrySchema = z.object({ repos: z.array(z.object({ name: z.string(), path: z.string() })) });
const foldersSchema = z.object({ repositories: z.array(z.object({ name: z.string(), path: z.string(), isGit: z.boolean() })) });

/** The repositories the server knows: those it scanned, and those in the workspace's own folder. */
async function knownRepos() {
  const [scanned, folders] = await Promise.allSettled([
    api.get('/workspace/repos').then(answer => registrySchema.parse(answer).repos),
    api.get('/workspace/repositories').then(answer => foldersSchema.parse(answer).repositories.filter(folder => folder.isGit)),
  ]);
  const found = new Map<string, string>();
  for (const answer of [scanned, folders]) {
    if (answer.status === 'fulfilled') for (const { path, name } of answer.value) found.set(path, name);
  }
  const failed = [scanned, folders].filter(answer => answer.status === 'rejected');
  if (failed.length) console.warn('Some known repositories could not be loaded', failed.map(answer => answer.reason));
  return { repos: [...found].map(([path, name]) => ({ path, name })).sort((a, b) => a.name.localeCompare(b.name)), incomplete: failed.length > 0 };
}

const OTHER = 'other';

function AddRepository({ workspaceId, repos, onAdd, onClose }: {
  workspaceId: string; repos: WorkspaceRepo[]; onAdd: (repo: { path: string; name: string }) => void; onClose: () => void;
}) {
  const known = useQuery({ queryKey: ['known-repositories', workspaceId], queryFn: knownRepos, retry: false, refetchOnMount: 'always' });
  const choices = known.data?.repos.filter(({ path }) => !repos.some(repo => repo.rootPath === path)) ?? [];
  const [picked, setPicked] = useState('');
  const [path, setPath] = useState('');
  const [error, setError] = useState('');
  const select = useRef<HTMLSelectElement>(null);
  const input = useRef<HTMLInputElement>(null);
  const typing = !known.isPending && (picked === OTHER || !choices.length);

  // The first field comes with the answer.
  const { isPending } = known;
  useEffect(() => { if (!isPending) (select.current ?? input.current)?.focus(); }, [isPending]);

  function add() {
    const folder = typing ? path.trim().replace(/(?<=[^/])\/+$/, '') : picked;
    if (!folder) return;
    if (repos.some(repo => repo.rootPath === folder)) { setError('This repository is already in the list.'); return; }
    onAdd({ path: folder, name: choices.find(choice => choice.path === folder)?.name ?? folderName(folder) });
  }

  return <form aria-label="Add a repository" className="setup-add project-form" onSubmit={event => { event.preventDefault(); add(); }}
    onKeyDown={event => { if (event.key === 'Escape' && !event.nativeEvent.isComposing) { event.preventDefault(); onClose(); } }}>
    {isPending && <p role="status" className="project-hint">Looking for repositories…</p>}
    {known.data?.incomplete && <p role="status" className="project-hint">Not every known repository could be loaded. You can type its folder.</p>}
    {choices.length > 0 && <>
      <label htmlFor="setup-known">Repository</label>
      <select ref={select} id="setup-known" value={picked} onChange={event => {
        const { value } = event.target;
        flushSync(() => { setPicked(value); setError(''); });
        if (value === OTHER) input.current?.focus();
      }}>
        <option value="" disabled>Choose a repository</option>
        {choices.map(choice => <option key={choice.path} value={choice.path}>{choice.name} · {choice.path}</option>)}
        <option value={OTHER}>Another folder…</option>
      </select>
    </>}
    {typing && <>
      <label htmlFor="setup-path">Folder on the server</label>
      <input ref={input} id="setup-path" value={path} placeholder="/path/to/repository" autoCapitalize="none" autoCorrect="off" spellCheck={false}
        onChange={event => { setPath(event.target.value); setError(''); }} />
    </>}
    {error && <p role="alert" className="project-error">{error}</p>}
    <div className="project-actions">
      <button type="button" className="desk-secondary" onClick={onClose}>Cancel</button>
      <button type="submit" className="desk-primary" disabled={typing ? !path.trim() : !picked}>Add</button>
    </div>
  </form>;
}

/** The repositories of a workspace. Nothing here is saved before the page's own Save. */
export function WorkspaceRepos({ workspaceId, repos, onChange }: {
  workspaceId: string; repos: WorkspaceRepo[]; onChange: (repos: WorkspaceRepo[]) => void;
}) {
  const [adding, setAdding] = useState(false);
  const [notice, setNotice] = useState('');
  const addButton = useRef<HTMLButtonElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const main = repos.find(repo => repo.isDefault);
  const full = repos.length >= WORKSPACE_PROJECT_LIMITS.repos;

  function closeForm() {
    flushSync(() => setAdding(false));
    addButton.current?.focus();
  }
  function add({ path, name }: { path: string; name: string }) {
    // The first one is most likely where the work is.
    const isDefault = !repos.length;
    onChange([...repos, { rootPath: path, name, baseBranch: null, isDefault, available: true, reason: null }]);
    setNotice(`${name} is added${isDefault ? ' as the default' : ''}. Save to keep it.`);
    closeForm();
  }
  function remove(gone: WorkspaceRepo) {
    const at = repos.indexOf(gone);
    flushSync(() => {
      onChange(repos.filter(repo => repo !== gone));
      setNotice(`${gone.name} is removed.${gone.isDefault && repos.length > 1 ? ' There is no default repository now.' : ''} Save to keep it that way.`);
    });
    const buttons = list.current?.querySelectorAll<HTMLButtonElement>('[data-remove]') ?? [];
    (buttons[Math.min(at, buttons.length - 1)] ?? addButton.current)?.focus();
  }

  return <section className="setup-card project-form" aria-labelledby="setup-repos-title">
    <h2 id="setup-repos-title">Repositories</h2>
    <p className="project-hint">Folders on the server that belong to this workspace. Removing one here does not delete it.</p>
    {!repos.length && <p className="project-empty">No repositories yet.</p>}
    {repos.length > 0 && <ul ref={list} aria-label="Repositories" className="setup-repos">{repos.map((repo, at) => {
      const label = repoLabel(repo, repos);
      return <li key={repo.rootPath}>
        <FolderGit2 size={18} aria-hidden />
        <div>
          <h3>{repo.name}{repo.isDefault && <span className="project-count">Default</span>}{!repo.available && <span className="project-count urgent">Not available</span>}</h3>
          <p className="project-hint">{repo.rootPath}</p>
          {!repo.available && <p className="setup-reason">{repo.reason ?? 'This folder cannot be used now.'}</p>}
        </div>
        <label>Base branch <span>(optional)</span>
          <input value={repo.baseBranch ?? ''} aria-label={`Base branch of ${label} (optional)`} autoCapitalize="none" autoCorrect="off" spellCheck={false}
            onChange={event => onChange(repos.map((other, index) => index === at ? { ...other, baseBranch: event.target.value || null } : other))} />
        </label>
        <button type="button" data-remove className="desk-secondary" aria-label={`Remove ${label}`} onClick={() => remove(repo)}><Trash2 size={15} aria-hidden />Remove</button>
      </li>;
    })}</ul>}
    {repos.length > 0 && <>
      <label htmlFor="setup-default">Default repository</label>
      <select id="setup-default" aria-describedby="setup-default-hint" value={main?.rootPath ?? ''}
        onChange={event => onChange(repos.map(repo => ({ ...repo, isDefault: repo.rootPath === event.target.value })))}>
        {repos.map(repo => <option key={repo.rootPath} value={repo.rootPath}>{repoLabel(repo, repos)}</option>)}
        <option value="">None</option>
      </select>
      {main && !main.available
        ? <p id="setup-default-hint" className="project-error">This one is not available, so new threads cannot start there. Choose another one.</p>
        : <p id="setup-default-hint" className="project-hint">{main ? 'New threads and sessions start there, unless you choose another folder.' : 'New threads and sessions start without a project folder.'}</p>}
    </>}
    <p role="status" className={notice ? 'project-hint' : 'sr-only'}>{notice}</p>
    {adding && <AddRepository workspaceId={workspaceId} repos={repos} onAdd={add} onClose={closeForm} />}
    <div><button ref={addButton} type="button" className="desk-secondary" hidden={adding} disabled={full}
      onClick={() => { setAdding(true); setNotice(''); }}><Plus size={16} aria-hidden />Add repository</button>
      {full && <p className="project-hint">A workspace has at most {WORKSPACE_PROJECT_LIMITS.repos} repositories.</p>}</div>
  </section>;
}
