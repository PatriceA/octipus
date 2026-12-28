import { Plus, RefreshCw, Trash2 } from 'lucide-react';
import { useEffect, useId, useRef, useState } from 'react';
import { flushSync } from 'react-dom';
import type { WorkspaceModel, WorkspaceModelOptions } from '../../../src/shared/workspace-project';
import { useWorkspaceModelOptions } from '@/hooks/useWorkspaceProject';

type Model = WorkspaceModelOptions['models'][number];

const SLOT_LABELS = { primary: 'Primary', backup: 'Backup', executor: 'Executor' } as const;

/** What a setting is for, such as "build, backup" or "the role writing". */
export const modelUse = ({ scope, name, slot }: Pick<WorkspaceModel, 'scope' | 'name' | 'slot'>) =>
  scope === 'role' ? `the role ${name}` : `${name}, ${slot}`;

const same = (a: Pick<WorkspaceModel, 'scope' | 'name' | 'slot'>, b: Pick<WorkspaceModel, 'scope' | 'name' | 'slot'>) =>
  a.scope === b.scope && a.name === b.name && a.slot === b.slot;

/** One model to choose. `general` is the choice that leaves it to the general setting. */
function ModelSelect({ label, name, setting, general, models, onChoose }: {
  label: string; name: string; setting?: WorkspaceModel; general?: string; models: Model[]; onChoose: (model: string) => void;
}) {
  const reason = useId();
  const chosen = setting?.modelName ?? '';
  const listed = models.some(model => model.name === chosen);
  const broken = setting && !setting.available;
  return <div>
    <label>{label}
      <select aria-label={name} value={chosen} aria-invalid={broken || undefined} aria-describedby={broken ? reason : undefined} onChange={event => onChoose(event.target.value)}>
        {general !== undefined && <option value="">{general}</option>}
        {chosen && !listed && <option value={chosen}>{chosen}{broken ? ' (not available)' : ''}</option>}
        {models.map(model => <option key={model.name} value={model.name}>{model.name}</option>)}
      </select>
    </label>
    {broken && <p id={reason} className="project-error">{setting.reason ?? 'This model cannot be used now.'} {setting.name === 'background' && setting.scope === 'topic' ? 'These jobs do not run until you choose another one.' : 'Agents that need it fail until you choose another one.'}</p>}
  </div>;
}

function AddRole({ roles, models, onAdd, onClose }: {
  roles: string[]; models: Model[]; onAdd: (role: string, model: string) => void; onClose: () => void;
}) {
  const [role, setRole] = useState('');
  const [model, setModel] = useState('');
  const first = useRef<HTMLSelectElement>(null);
  useEffect(() => { first.current?.focus(); }, []);
  return <form aria-label="Set a model for a role" className="setup-add project-form"
    onSubmit={event => { event.preventDefault(); if (role && model) onAdd(role, model); }}
    onKeyDown={event => { if (event.key === 'Escape' && !event.nativeEvent.isComposing) { event.preventDefault(); onClose(); } }}>
    <label htmlFor="setup-model-role">Role</label>
    <select ref={first} id="setup-model-role" value={role} onChange={event => setRole(event.target.value)}>
      <option value="" disabled>Choose a role</option>
      {roles.map(name => <option key={name} value={name}>{name === 'general' ? 'general (the chat itself)' : name}</option>)}
    </select>
    <label htmlFor="setup-model-name">Model</label>
    <select id="setup-model-name" value={model} onChange={event => setModel(event.target.value)}>
      <option value="" disabled>Choose a model</option>
      {models.map(({ name }) => <option key={name} value={name}>{name}</option>)}
    </select>
    <div className="project-actions">
      <button type="button" className="desk-secondary" onClick={onClose}>Cancel</button>
      <button type="submit" className="desk-primary" disabled={!role || !model}>Add</button>
    </div>
  </form>;
}

/** The models of a workspace. Nothing here is saved before the page's own Save. */
export function WorkspaceModels({ workspaceId, models, onChange }: {
  workspaceId: string; models: WorkspaceModel[]; onChange: (models: WorkspaceModel[]) => void;
}) {
  const query = useWorkspaceModelOptions(workspaceId);
  const [adding, setAdding] = useState(false);
  const [notice, setNotice] = useState('');
  const addButton = useRef<HTMLButtonElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const options = query.data;
  const roleSettings = models.filter(model => model.scope === 'role');
  const freeRoles = options?.roles.map(({ role }) => role).filter(role => !roleSettings.some(({ name }) => name === role)) ?? [];

  function choose(use: Pick<WorkspaceModel, 'scope' | 'name' | 'slot'>, modelName: string) {
    if (!modelName) { onChange(models.filter(model => !same(model, use))); return; }
    const { scope, name, slot } = use;
    const next = { scope, name, slot, modelName, available: true, reason: null };
    // In its place, so the list does not move under the keyboard.
    onChange(models.some(model => same(model, use)) ? models.map(model => same(model, use) ? next : model) : [...models, next]);
  }
  function closeForm() {
    flushSync(() => setAdding(false));
    addButton.current?.focus();
  }
  function add(role: string, model: string) {
    choose({ scope: 'role', name: role, slot: 'primary' }, model);
    setNotice(`The role ${role} uses ${model}. Save to keep it.`);
    closeForm();
  }
  function remove(gone: WorkspaceModel) {
    const at = roleSettings.indexOf(gone);
    flushSync(() => {
      choose(gone, '');
      setNotice(`The role ${gone.name} uses the model of its topic. Save to keep it that way.`);
    });
    const buttons = list.current?.querySelectorAll<HTMLButtonElement>('[data-remove]') ?? [];
    (buttons[Math.min(at, buttons.length - 1)] ?? addButton.current)?.focus();
  }

  return <section className="setup-card project-form" aria-labelledby="setup-models-title">
    <h2 id="setup-models-title">Models</h2>
    <p className="project-hint">Models for the work of this workspace. The general setting is that of the Topics page, or your own model for the topic. The primary does the work, and the executor runs steps that are already planned. The backup steps in for agents and pipeline steps when their model fails, not for the chat&apos;s own answer. A model you choose in a chat goes first.</p>
    {!options && (query.isError
      ? <div role="alert" className="project-error"><p>The models could not be loaded. {query.error.message}</p>
        <button type="button" className="project-link" onClick={() => void query.refetch()}>Retry <RefreshCw size={13} aria-hidden /></button></div>
      : <p role="status" className="project-empty">Loading the models…</p>)}
    {options && <>
      <ul aria-label="Models by topic" className="setup-models">{options.topics.map(topic => <li key={topic.topic}>
        <h3>{topic.label}</h3>
        {topic.topic === 'background' && <p className="project-hint">Small jobs beside the chat, such as remembering facts. Each is one call, so there is no backup and no executor.{!topic.primary && ' No general model is set, so they are off: a model here turns them on in this workspace, and they use tokens.'}</p>}
        <div className="setup-model-fields">{topic.slots.map(slot => {
          const use = { scope: 'topic', name: topic.topic, slot } as const;
          return <ModelSelect key={slot} label={SLOT_LABELS[slot]} name={`${topic.label}: ${SLOT_LABELS[slot]}`} setting={models.find(model => same(model, use))}
            general={`General setting (${topic[slot] ?? 'none'})`} models={options.models} onChoose={model => choose(use, model)} />;
        })}</div>
      </li>)}</ul>
      <h3 id="setup-roles-title">Models for roles</h3>
      <p className="project-hint">A role&apos;s model goes before the primary of its topic. Backup and executor stay those of the topic.</p>
      {roleSettings.length > 0 && <ul ref={list} aria-label="Models by role" className="setup-models">{roleSettings.map(setting => <li key={setting.name}>
        <h3>{setting.name}</h3>
        <ModelSelect label="Model" name={`Model of the role ${setting.name}`} setting={setting} models={options.models} onChoose={model => choose(setting, model)} />
        <button type="button" data-remove className="desk-secondary" aria-label={`Remove the model of the role ${setting.name}`} onClick={() => remove(setting)}><Trash2 size={15} aria-hidden />Remove</button>
      </li>)}</ul>}
      <p role="status" className={notice ? 'project-hint' : 'sr-only'}>{notice}</p>
      {adding && <AddRole roles={freeRoles} models={options.models} onAdd={add} onClose={closeForm} />}
      <div><button ref={addButton} type="button" className="desk-secondary" hidden={adding} disabled={!freeRoles.length || !options.models.length}
        onClick={() => { setAdding(true); setNotice(''); }}><Plus size={16} aria-hidden />Set a model for a role</button></div>
    </>}
  </section>;
}
