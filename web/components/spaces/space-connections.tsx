'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Pause, Pencil, Play, Plug, Trash2, Wrench } from 'lucide-react';
import Link from 'next/link';
import { useId, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { api, retryNewScope } from '@/lib/api';
import { plain } from '@/lib/visible-text';
import type { SpaceRole } from '@/lib/workspace-context';
import { SENSITIVITY_EXAMPLES } from '../../../src/shared/attachment-sensitivity';
import { PROTECTION_LEVELS, PROTECTION_LEVEL_LABELS } from '../../../src/shared/protection';

interface Connection {
  id: string;
  name: string;
  transport: 'stdio' | 'http';
  protectionLevel: 1 | 2 | 3 | 4;
  callTimeoutSeconds: number;
  /** `orphaned`: whoever set it up is no longer administrator and owner. */
  state: 'active' | 'paused' | 'archived' | 'orphaned';
  /** Names of the tools released for reading. */
  tools: string[];
  /** Names of the tools released for proposing changes. */
  proposeTools: string[];
  changeTtlHours: number;
}

/** A tool that reads the entry a change is about; its arguments, each with the argument of the change that has the value. */
interface Check {
  tool: string;
  arguments: Record<string, string>;
}

interface Definition {
  name: string;
  title?: string;
  description?: string;
  inputSchema?: unknown;
  outputSchema?: unknown;
  annotations?: { readOnlyHint?: boolean };
}

interface Tool {
  name: string;
  state: 'blocked' | 'read' | 'propose' | 'changed' | 'gone';
  hash: string | null;
  definition: Definition | null;
  /** What an owner released, where the server says something else now. */
  releasedDefinition: Definition | null;
  check: Check | null;
}

const buttonClass = 'inline-flex items-center gap-1.5 px-2.5 py-1 text-[12px] rounded-xs border border-outline-variant/60 text-on-surface-variant hover:text-on-surface hover:bg-surface-container-high disabled:opacity-50 cursor-pointer';
const primaryClass = 'inline-flex items-center gap-1.5 px-2.5 py-1 text-[12px] rounded-xs bg-primary text-on-primary hover:bg-primary-dim disabled:opacity-50 cursor-pointer';
const inputClass = 'block w-full min-w-0 px-2 py-1 bg-surface-container-low border border-outline-variant rounded-xs text-[13px] text-on-surface focus:outline-none focus:border-primary';
const preClass = 'max-h-64 overflow-auto whitespace-pre-wrap break-words rounded-xs border border-outline-variant/40 p-2 font-mono text-[12px] text-on-surface';

const STATES: Record<Connection['state'], string> = {
  active: 'on',
  paused: 'paused',
  archived: 'off: the space is archived',
  orphaned: 'off: whoever set it up is no longer an administrator and owner here',
};
const TOOL_STATES: Record<Tool['state'], string> = {
  blocked: 'blocked',
  read: 'agents can read with it',
  propose: 'agents can propose changes with it',
  changed: 'blocked: the server changed it',
  gone: 'no longer offered',
};

/** `NAME=value` or `Name: value` lines as an object; a line without the mark is named in the error. */
function pairs(text: string, mark: '=' | ':'): Record<string, string> {
  const out: Record<string, string> = {};
  for (const line of text.split('\n').map(l => l.trim()).filter(Boolean)) {
    const at = line.indexOf(mark);
    if (at < 1) throw new Error(`Write one ${mark === '=' ? 'NAME=value' : 'Name: value'} per line`);
    out[line.slice(0, at).trim()] = line.slice(at + 1).trim();
  }
  return out;
}

function readEndpoint(form: FormData) {
  const get = (name: string) => String(form.get(name) ?? '');
  if (get('transport') === 'http') {
    return { transport: 'http', url: get('url').trim(), headers: pairs(get('headers'), ':') };
  }
  return {
    transport: 'stdio',
    command: get('command').trim(),
    args: get('args').split('\n').map(a => a.trim()).filter(Boolean),
    env: pairs(get('env'), '='),
  };
}

function Field({ label, help, children }: { label: string; help?: string; children: (props: { id: string; 'aria-describedby'?: string }) => ReactNode }) {
  const id = useId();
  return (
    <div className="space-y-1 text-[12px]">
      <label htmlFor={id} className="block text-on-surface">{label}</label>
      {children({ id, 'aria-describedby': help ? `${id}-help` : undefined })}
      {help && <p id={`${id}-help`} className="text-on-surface-variant">{help}</p>}
    </div>
  );
}

function EndpointFields({ focus }: { focus?: boolean }) {
  const [transport, setTransport] = useState('stdio');
  return (
    <>
      <Field label="Kind">
        {p => (
          <select {...p} name="transport" value={transport} autoFocus={focus} onChange={e => setTransport(e.target.value)} className={inputClass}>
            <option value="stdio">A program on the Octipus machine</option>
            <option value="http">An address (HTTP)</option>
          </select>
        )}
      </Field>
      {transport === 'stdio' ? (
        <>
          <Field label="Program" help="It runs with the rights of Octipus. Only use programs you trust.">
            {p => <input {...p} name="command" required maxLength={1000} autoComplete="off" spellCheck={false} className={inputClass} />}
          </Field>
          <Field label="Arguments" help="One per line.">
            {p => <textarea {...p} name="args" rows={3} spellCheck={false} className={inputClass} />}
          </Field>
          <Field label="Environment" help="One NAME=value per line, for example a login. Nobody can read it here again.">
            {p => <textarea {...p} name="env" rows={2} autoComplete="off" spellCheck={false} className={inputClass} />}
          </Field>
        </>
      ) : (
        <>
          <Field label="Address">
            {p => <input {...p} name="url" type="url" required maxLength={2000} placeholder="https://" autoComplete="off" className={inputClass} />}
          </Field>
          <Field label="Headers" help="One Name: value per line, for example a login. Nobody can read them here again.">
            {p => <textarea {...p} name="headers" rows={2} autoComplete="off" spellCheck={false} className={inputClass} />}
          </Field>
        </>
      )}
    </>
  );
}

/** Name, protection level and time limit. No level is preselected. */
function CommonFields({ connection }: { connection?: Connection }) {
  return (
    <>
      <Field label="Name" help="What members and their agents see.">
        {p => <input {...p} name="name" required maxLength={80} defaultValue={connection?.name} autoFocus autoComplete="off" className={inputClass} />}
      </Field>
      <Field label="Protection level" help="How sensitive the answers are. With protection levels on, a conversation that read them continues only on models allowed for that level.">
        {p => (
          <select {...p} name="protectionLevel" required defaultValue={connection?.protectionLevel ?? ''} className={inputClass}>
            <option value="" disabled>Choose a level</option>
            {PROTECTION_LEVELS.map(l => (
              <option key={l} value={l}>{l}: {PROTECTION_LEVEL_LABELS[l]} ({SENSITIVITY_EXAMPLES[l]})</option>
            ))}
          </select>
        )}
      </Field>
      <Field label="Seconds to wait for an answer">
        {p => <input {...p} name="callTimeoutSeconds" type="number" min={5} max={600} required defaultValue={connection?.callTimeoutSeconds ?? 60} className={inputClass} />}
      </Field>
      {connection && (
        <Field label="Hours a proposed change waits for approval">
          {p => <input {...p} name="changeTtlHours" type="number" min={1} max={720} required defaultValue={connection.changeTtlHours} className={inputClass} />}
        </Field>
      )}
    </>
  );
}

function readCommon(form: FormData) {
  return {
    name: String(form.get('name')).trim(),
    protectionLevel: Number(form.get('protectionLevel')),
    callTimeoutSeconds: Number(form.get('callTimeoutSeconds')),
  };
}

function Form({ label, action, children, onSave, onClose }: {
  label: string;
  action: string;
  children: ReactNode;
  onSave: (form: FormData) => Promise<unknown>;
  onClose: () => void;
}) {
  const save = useMutation({ mutationFn: onSave, onSuccess: onClose });
  const submit = (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    save.mutate(new FormData(e.currentTarget));
  };
  return (
    <form aria-label={label} onSubmit={submit} className="space-y-3 border-t border-outline-variant/40 pt-3">
      {children}
      {save.error && <p role="alert" className="text-[12px] text-error">! {plain(save.error.message)}</p>}
      <div className="flex flex-wrap gap-2">
        <button type="submit" className={primaryClass} disabled={save.isPending}>{save.isPending ? 'Saving…' : action}</button>
        <button type="button" className={buttonClass} onClick={onClose}>Cancel</button>
      </div>
    </form>
  );
}

/** A server's own words about a tool, with everything in them to be seen. */
const written = (definition: Definition | null) => plain(JSON.stringify(definition, null, 2));

function argumentsOf(tool: Tool | undefined): string[] {
  const schema = tool?.definition?.inputSchema as { properties?: Record<string, unknown> } | undefined;
  return Object.keys(schema?.properties ?? {});
}

/** Releases `tool` for proposing changes, with the tool that reads the entry before and right before the change. */
function ProposeForm({ tool, readers, onRelease, onClose, busy }: {
  tool: Tool;
  readers: Tool[];
  onRelease: (check: Check | null) => void;
  onClose: () => void;
  busy: boolean;
}) {
  const [checkTool, setCheckTool] = useState(tool.check?.tool ?? readers.find(r => argumentsOf(r).some(a => argumentsOf(tool).includes(a)))?.name ?? '');
  const own = argumentsOf(tool);
  const name = plain(tool.name);
  const reader = readers.find(r => r.name === checkTool);
  const submit = (e: FormEvent<HTMLFormElement>) => {
    e.preventDefault();
    const form = new FormData(e.currentTarget);
    const chosen = argumentsOf(reader).map(a => [a, String(form.get(`argument:${a}`) ?? '')]).filter(([, from]) => from);
    onRelease(reader ? { tool: reader.name, arguments: Object.fromEntries(chosen) } : null);
  };
  return (
    <form aria-label={`Release ${name} for proposing changes`} onSubmit={submit} className="space-y-3 rounded-xs border border-outline-variant/40 p-2">
      <Field label="Check the entry with" help="Octipus reads the entry when a change is proposed and again right before it runs. If it was changed in between, nothing is sent. Release the tool that reads an entry first.">
        {p => (
          <select {...p} autoFocus value={reader?.name ?? ''} onChange={e => setCheckTool(e.target.value)} className={inputClass}>
            <option value="">No check: somebody else’s change can be overwritten</option>
            {readers.map(r => <option key={r.name} value={r.name}>{plain(r.name)}</option>)}
          </select>
        )}
      </Field>
      {reader && argumentsOf(reader).map(a => (
        <Field key={`${reader.name} ${a}`} label={`${plain(a)} of ${plain(reader.name)} comes from`}>
          {p => (
            <select {...p} name={`argument:${a}`} defaultValue={tool.check?.tool === reader.name ? tool.check.arguments[a] ?? '' : own.includes(a) ? a : ''} className={inputClass}>
              <option value="">Nothing, leave it out</option>
              {own.map(o => <option key={o} value={o}>{plain(o)} of {name}</option>)}
            </select>
          )}
        </Field>
      ))}
      <div className="flex flex-wrap gap-2">
        <button type="submit" className={primaryClass} disabled={busy}>Release for proposing</button>
        <button type="button" className={buttonClass} onClick={onClose}>Cancel</button>
      </div>
    </form>
  );
}

function ToolRow({ tool, readers, path, onChanged }: { tool: Tool; readers: Tool[]; path: string; onChanged: () => void }) {
  const [proposing, setProposing] = useState(false);
  const name = plain(tool.name);
  const proposeButton = useRef<HTMLButtonElement>(null);
  const closeForm = () => { setProposing(false); proposeButton.current?.focus(); };
  const set = useMutation({
    mutationFn: (v: { mode: 'read' | 'propose' | 'blocked'; check?: Check | null }) =>
      api.put(path, v.mode === 'blocked' ? { name: tool.name, mode: v.mode } : { name: tool.name, hash: tool.hash, mode: v.mode, ...(v.check && { check: v.check }) }),
    onSuccess: (_, v) => { if (v.mode === 'propose') closeForm(); onChanged(); },
  });
  const readOnly = tool.definition?.annotations?.readOnlyHint === true;
  const release = () => {
    if (readOnly || window.confirm(`The server does not say that ${name} only reads. Release it only if you know that it changes nothing.`)) {
      set.mutate({ mode: 'read' });
    }
  };
  return (
    <li className="space-y-1.5 py-2.5" aria-label={name}>
      <div className="flex flex-wrap items-center gap-2">
        <span className="min-w-0 grow basis-40 break-words font-mono text-[13px] text-on-surface">{name}</span>
        <span className="text-[12px] text-on-surface-variant">{TOOL_STATES[tool.state]}</span>
        {(tool.state === 'blocked' || tool.state === 'changed') && (
          <button type="button" className={buttonClass} disabled={set.isPending} onClick={release} aria-label={`Release for reading: ${name}`}>
            Release for reading
          </button>
        )}
        {tool.definition && tool.state !== 'read' && (
          <button ref={proposeButton} type="button" className={buttonClass} aria-expanded={proposing} onClick={() => setProposing(!proposing)} aria-label={`${tool.state === 'propose' ? 'Change the check' : 'Release for proposing'}: ${name}`}>
            {tool.state === 'propose' ? 'Change the check' : 'Release for proposing'}
          </button>
        )}
        {tool.state !== 'blocked' && (
          <button type="button" className={buttonClass} disabled={set.isPending} onClick={() => set.mutate({ mode: 'blocked' })} aria-label={`Block ${name}`}>
            Block
          </button>
        )}
      </div>
      {tool.state === 'propose' && (
        <p className="break-words text-[12px] text-on-surface-variant">
          {tool.check ? `Checked with ${plain(tool.check.tool)} before it runs.` : 'Not checked: a change can overwrite one that somebody else made.'}
        </p>
      )}
      {proposing && tool.definition && (
        <ProposeForm tool={tool} readers={readers} busy={set.isPending} onRelease={check => set.mutate({ mode: 'propose', check })} onClose={closeForm} />
      )}
      {tool.definition && (
        <>
          {tool.definition.title && <p className="break-words text-[12px] text-on-surface">{plain(tool.definition.title)}</p>}
          {tool.definition.description && <p className="whitespace-pre-wrap text-[12px] text-on-surface">{plain(tool.definition.description)}</p>}
          <p className="text-[12px] text-on-surface-variant">
            {readOnly ? 'The server says it only reads.' : 'The server does not say that it only reads.'}
          </p>
        </>
      )}
      {tool.state === 'changed' && (
        <div className="space-y-1 text-[12px] text-on-surface-variant">
          <p>Released:</p>
          <pre tabIndex={0} aria-label={`${name} as released`} className={preClass}>{written(tool.releasedDefinition)}</pre>
          <p>Now:</p>
          <pre tabIndex={0} aria-label={`${name} now`} className={preClass}>{written(tool.definition)}</pre>
        </div>
      )}
      {tool.definition && tool.state !== 'changed' && (
        <details className="text-[12px] text-on-surface-variant">
          <summary className="cursor-pointer">Everything the server says about it</summary>
          <pre tabIndex={0} aria-label={`Definition of ${name}`} className={`mt-1 ${preClass}`}>{written(tool.definition)}</pre>
        </details>
      )}
      {set.error && <p role="alert" className="text-[12px] text-error">! {plain(set.error.message)}</p>}
    </li>
  );
}

function Tools({ spaceId, connection, onChanged }: { spaceId: string; connection: Connection; onChanged: () => void }) {
  const path = `/spaces/${spaceId}/connections/${connection.id}/tools`;
  const q = useQuery({
    queryKey: ['space', spaceId, 'connections', connection.id, 'tools'],
    queryFn: () => api.get<{ tools: Tool[] }>(path),
    retry: retryNewScope,
    // What the server offers now, each time this is opened.
    staleTime: 0,
    gcTime: 0,
  });
  return (
    <div className="border-t border-outline-variant/40 pt-2">
      <p className="text-[12px] text-on-surface-variant">
        A tool stays blocked until you release it. Agents use what is released for reading without asking, so release only tools that
        read for that. With one released for proposing they prepare a change; an owner or editor approves each before it runs.
      </p>
      {q.isPending && <p role="status" className="py-2 text-[12px]">Asking the server…</p>}
      {q.error && (
        <div className="space-y-2 py-2">
          <p role="alert" className="text-[12px] text-error">! {plain(q.error.message)}</p>
          <button type="button" className={buttonClass} disabled={q.isFetching} onClick={() => q.refetch()}>Try again</button>
        </div>
      )}
      {!q.error && q.data?.tools.length === 0 && <p className="py-2 text-[12px]">The server offers no tools.</p>}
      {!q.error && q.data && q.data.tools.length > 0 && (
        <ul aria-label={`Tools of ${plain(connection.name)}`} className="divide-y divide-outline-variant/40">
          {q.data.tools.map(tool => (
            <ToolRow key={tool.name} tool={tool} readers={q.data.tools.filter(t => t.state === 'read')} path={path} onChanged={() => { void q.refetch(); onChanged(); }} />
          ))}
        </ul>
      )}
    </div>
  );
}

type Open = 'tools' | 'edit' | 'endpoint' | null;

function ConnectionRow({ spaceId, connection, canManage, canSetUp, onChanged, onRemoved }: {
  spaceId: string;
  connection: Connection;
  canManage: boolean;
  canSetUp: boolean;
  onChanged: () => Promise<unknown>;
  onRemoved: () => void;
}) {
  const [open, setOpen] = useState<Open>(null);
  const heading = useRef<HTMLHeadingElement>(null);
  const path = `/spaces/${spaceId}/connections/${connection.id}`;
  const paused = connection.state === 'paused';
  const pause = useMutation({ mutationFn: () => api.patch(path, { paused: !paused }), onSuccess: onChanged });
  const remove = useMutation({ mutationFn: () => api.delete(path), onSuccess: () => { void onChanged(); onRemoved(); } });
  const toggle = (what: Open) => setOpen(open === what ? null : what);
  const close = () => { setOpen(null); heading.current?.focus(); };
  const saved = (work: Promise<unknown>) => work.then(onChanged);
  const error = pause.error ?? remove.error;
  const name = plain(connection.name);
  return (
    <li className="space-y-2 px-3 py-2.5 text-[13px]">
      <div className="space-y-0.5">
        <h3 ref={heading} tabIndex={-1} className="break-words font-semibold text-on-surface focus:outline-none">{name}</h3>
        <p className="text-[12px] text-on-surface-variant">
          {STATES[connection.state]}
          {' · '}{connection.transport === 'http' ? 'address' : 'program'}
          {' · '}protection level {connection.protectionLevel}
        </p>
        <p className="break-words text-[12px] text-on-surface-variant">
          {connection.tools.length ? <>Agents read with: <span className="text-on-surface">{plain(connection.tools.join(', '))}</span></> : connection.proposeTools.length === 0 && 'No tool is released yet.'}
        </p>
        {connection.proposeTools.length > 0 && (
          <p className="break-words text-[12px] text-on-surface-variant">
            They propose changes with: <span className="text-on-surface">{plain(connection.proposeTools.join(', '))}</span>
          </p>
        )}
      </div>
      {canManage && (
        <div className="flex flex-wrap gap-2">
          {connection.state === 'active' && (
            <button type="button" className={buttonClass} aria-expanded={open === 'tools'} aria-label={`Tools of ${name}`} onClick={() => toggle('tools')}>
              <Wrench className="w-3.5 h-3.5" aria-hidden /> Tools
            </button>
          )}
          <button type="button" className={buttonClass} aria-expanded={open === 'edit'} aria-label={`Edit ${name}`} onClick={() => toggle('edit')}>
            <Pencil className="w-3.5 h-3.5" aria-hidden /> Edit
          </button>
          {canSetUp && (
            <button type="button" className={buttonClass} aria-expanded={open === 'endpoint'} aria-label={`Set up again: ${name}`} onClick={() => toggle('endpoint')}>
              <Plug className="w-3.5 h-3.5" aria-hidden /> Set up again
            </button>
          )}
          <button type="button" className={buttonClass} disabled={pause.isPending} aria-label={`${paused ? 'Resume' : 'Pause'} ${name}`} onClick={() => pause.mutate()}>
            {paused ? <Play className="w-3.5 h-3.5" aria-hidden /> : <Pause className="w-3.5 h-3.5" aria-hidden />} {paused ? 'Resume' : 'Pause'}
          </button>
          <button
            type="button"
            className={buttonClass}
            disabled={remove.isPending}
            aria-label={`Remove ${name}`}
            onClick={() => window.confirm(`Remove ${name}? Its address and login are deleted.`) && remove.mutate()}
          >
            <Trash2 className="w-3.5 h-3.5" aria-hidden /> Remove
          </button>
        </div>
      )}
      {error && <p role="alert" className="text-[12px] text-error">! {plain(error.message)}</p>}
      {canManage && open === 'tools' && connection.state === 'active' && (
        <Tools spaceId={spaceId} connection={connection} onChanged={() => void onChanged()} />
      )}
      {canManage && open === 'edit' && (
        <Form label={`Edit ${name}`} action="Save" onClose={close} onSave={form => saved(api.patch(path, { ...readCommon(form), changeTtlHours: Number(form.get('changeTtlHours')) }))}>
          <CommonFields connection={connection} />
        </Form>
      )}
      {canManage && canSetUp && open === 'endpoint' && (
        <Form label={`Set up ${name} again`} action="Save" onClose={close} onSave={form => saved(api.put(`${path}/endpoint`, { endpoint: readEndpoint(form) }))}>
          <p className="text-[12px] text-on-surface-variant">
            This replaces the program or address and the login. Released tools stay released as long as the new server describes them the same way.
          </p>
          <EndpointFields focus />
        </Form>
      )}
    </li>
  );
}

/**
 * Space settings → Connections (docs/PROJECT-CONNECTIONS.md): MCP servers that
 * the agents of the members use through this Octipus. An administrator who is
 * an owner sets one up, owners release its tools, members see what there is.
 * The address and the login never reach the browser again.
 */
export function SpaceConnections({ spaceId, role, archived }: { spaceId: string; role: SpaceRole; archived: boolean }) {
  const qc = useQueryClient();
  const heading = useRef<HTMLHeadingElement>(null);
  const [adding, setAdding] = useState(false);
  const q = useQuery({
    queryKey: ['space', spaceId, 'connections'],
    queryFn: () => api.get<{ connections: Connection[]; canSetUp: boolean }>(`/spaces/${spaceId}/connections`),
    enabled: role !== 'guest',
  });
  const openQ = useQuery({
    queryKey: ['space', spaceId, 'changes', 'count'],
    queryFn: () => api.get<{ changes: unknown[] }>(`/spaces/${spaceId}/changes`),
    enabled: role !== 'guest',
    retry: retryNewScope,
  });
  if (role === 'guest') return null;
  const reload = () => Promise.all([
    qc.invalidateQueries({ queryKey: ['space', spaceId, 'connections'], exact: true }),
    qc.invalidateQueries({ queryKey: ['space', spaceId, 'activity'] }),
  ]);
  const canManage = role === 'owner' && !archived;
  const canSetUp = canManage && !!q.data?.canSetUp;
  const focusHeading = () => heading.current?.focus();
  return (
    <section aria-label="Connections" className="space-y-2">
      <h2 ref={heading} tabIndex={-1} className="section-label focus:outline-none">connections</h2>
      <p className="text-[12px] text-on-surface-variant">
        MCP servers that the agents of this space use through this Octipus, for every member who may ask the agent. Nobody needs a
        login of their own, and nobody sees the one stored here.{' '}
        <Link href={`/spaces/${spaceId}/changes`} className="text-primary underline">
          Proposed changes{openQ.data?.changes.length ? ` (${openQ.data.changes.length} open)` : ''}
        </Link>
      </p>
      {q.isPending && <p role="status" className="text-[12px]">Loading…</p>}
      {q.error && (
        <div className="space-y-2">
          <p role="alert" className="text-[12px] text-error">! {plain(q.error.message)}</p>
          <button type="button" className={buttonClass} disabled={q.isFetching} onClick={() => q.refetch()}>Try again</button>
        </div>
      )}
      {q.data && (
        <div className="term-frame rounded-xs">
          {q.data.connections.length === 0 ? (
            <p className="px-3 py-3 text-[12px] text-on-surface-variant">
              Nothing is connected yet.{canManage && !canSetUp && ' An administrator of this Octipus who is an owner here can add a connection.'}
            </p>
          ) : (
            <ul className="divide-y divide-outline-variant/40">
              {q.data.connections.map(c => (
                <ConnectionRow key={c.id} spaceId={spaceId} connection={c} canManage={canManage} canSetUp={canSetUp} onChanged={reload} onRemoved={focusHeading} />
              ))}
            </ul>
          )}
        </div>
      )}
      {canSetUp && !adding && (
        <button type="button" className={buttonClass} onClick={() => setAdding(true)}>
          <Plug className="w-3.5 h-3.5" aria-hidden /> Add connection
        </button>
      )}
      {canSetUp && adding && (
        <Form
          label="Add connection"
          action="Add"
          onClose={() => { setAdding(false); focusHeading(); }}
          onSave={form => api.post(`/spaces/${spaceId}/connections`, { ...readCommon(form), endpoint: readEndpoint(form) }).then(reload)}
        >
          <CommonFields />
          <EndpointFields />
        </Form>
      )}
    </section>
  );
}
