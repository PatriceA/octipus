'use client';

/**
 * Agent packages on the Skills page (docs/AGENT-PACKAGES.md): one file with a
 * persona, roles, skills, the connectors they need, schedules and sample
 * tasks. A package is read in full before anything is written; only what is
 * ticked is installed, schedules switched off and connectors not at all.
 */
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Loader2, ShieldAlert, X } from 'lucide-react';
import Link from 'next/link';
import { useState } from 'react';
import { Portal } from '@/components/ui/portal';
import { api } from '@/lib/api';
import { promptHref } from '@/lib/prompt-link';
import { cn } from '@/lib/utils';
import catalog from '../../../src/shared/mcp-catalog.json';

interface Finding { kind: string; where: string; message: string }
interface PackageRole {
  role: string;
  displayName?: string;
  description?: string;
  systemPromptTemplate: string;
  toolIds: string[];
  criticalRules?: string[];
  readOnly?: boolean;
  spawns?: string[];
  spawnedBy?: string[];
  limits?: Record<string, number>;
  problem: string | null;
}
interface PackageSkill {
  name: string;
  examplePrompt?: string;
  description: string;
  content: string;
  principles: string[];
  bestPractices: string[];
  antiPatterns: string[];
  frameworks: string[];
  roles?: string[];
  exists: boolean;
}
interface Preview {
  contentHash: string;
  name: string;
  description: string;
  persona: { name: string; tone?: string; narration?: string } | null;
  roles: PackageRole[];
  skills: PackageSkill[];
  connectors: Array<{ name: string; url: string; why: string; configured: boolean | null }>;
  schedules: Array<{ name: string; cron: string; timezone?: string; prompt: string; exists: boolean }>;
  tryIt: string[];
  findings: Finding[];
}
interface Installed {
  installed: { roles: string[]; skills: string[]; schedules: string[]; persona: boolean };
  skipped: Array<{ kind: string; name: string; why: string }>;
  tryIt: string[];
}
interface ExportableSkill { id: string; name: string; mounted?: boolean }

const message = (err: unknown, fallback: string) => (err instanceof Error && err.message ? err.message : fallback);
const primary = 'px-4 py-2 text-sm bg-primary text-on-primary rounded-xs cursor-pointer disabled:opacity-50 disabled:cursor-default';
const field = 'w-full px-3 py-2 bg-surface-container-low border border-outline-variant/10 rounded-lg text-sm text-on-surface';

function Warnings({ findings }: { findings: Finding[] }) {
  if (findings.length === 0) return null;
  return (
    <div role="alert" className="rounded-lg border border-error/40 bg-error-container/30 p-3 space-y-1">
      <p className="flex items-center gap-1.5 text-sm font-medium text-on-surface">
        <ShieldAlert className="w-4 h-4" /> Look at these first
      </p>
      <ul className="text-xs text-on-surface-variant space-y-0.5">
        {findings.map((f) => <li key={`${f.kind}:${f.where}`}><span className="font-medium text-on-surface">{f.where}:</span> {f.message}</li>)}
      </ul>
    </div>
  );
}

function Pick({ label, checked, disabled, onChange, children }: {
  label: string; checked: boolean; disabled?: boolean; onChange: (on: boolean) => void; children?: React.ReactNode;
}) {
  return (
    <div className="rounded-lg bg-surface-container-low p-3 space-y-1">
      <label className="flex items-center gap-2 text-sm text-on-surface">
        <input type="checkbox" checked={checked} disabled={disabled} onChange={(e) => onChange(e.target.checked)} />
        {label}
      </label>
      {children}
    </div>
  );
}

function Full({ summary, text }: { summary: string; text: string }) {
  return (
    <details className="text-xs text-on-surface-variant">
      <summary className="cursor-pointer">{summary}</summary>
      <pre className="mt-1 max-h-48 overflow-auto whitespace-pre-wrap break-words">{text}</pre>
    </details>
  );
}

function Section({ title, note, children }: { title: string; note?: string; children: React.ReactNode }) {
  return (
    <section className="space-y-2">
      <h3 className="text-sm font-semibold text-on-surface">{title}</h3>
      {note && <p className="text-xs text-on-surface-variant">{note}</p>}
      {children}
    </section>
  );
}

const roleDetails = (role: PackageRole) => [
  `Tools: ${role.toolIds.join(', ')}`,
  role.readOnly ? 'Read only' : '',
  role.spawns?.length ? `Starts: ${role.spawns.join(', ')}` : '',
  role.spawnedBy?.length ? `Started by: ${role.spawnedBy.join(', ')}` : '',
  role.limits ? `Limits: ${Object.entries(role.limits).map(([k, v]) => `${k} ${v}`).join(', ')}` : '',
].filter(Boolean).join(' · ');

const skillText = (skill: PackageSkill) => [
  ...(skill.examplePrompt ? [`Try skill writes:\n${skill.examplePrompt}`] : []),
  skill.content,
  ...(['principles', 'bestPractices', 'antiPatterns', 'frameworks'] as const)
    .filter((key) => skill[key].length)
    .map((key) => `${key}:\n${skill[key].map((line) => `- ${line}`).join('\n')}`),
].join('\n\n');

type Picks = { persona: boolean; roles: Set<string>; skills: Set<string>; schedules: Set<string> };

const toggled = (set: Set<string>, value: string, on: boolean) => {
  const next = new Set(set);
  if (on) next.add(value);
  else next.delete(value);
  return next;
};

function Install() {
  const queryClient = useQueryClient();
  const [text, setText] = useState('');
  const [preview, setPreview] = useState<Preview | null>(null);
  const [picks, setPicks] = useState<Picks>({ persona: false, roles: new Set(), skills: new Set(), schedules: new Set() });
  const [done, setDone] = useState<Installed | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  const change = (value: string) => { setText(value); setPreview(null); setDone(null); setError(''); };

  const review = async () => {
    setError('');
    setBusy(true);
    try {
      const result = await api.post<Preview>('/agent-packages/preview', { package: text });
      setPreview(result);
      // The persona replaces the user's own, so it starts unticked.
      setPicks({
        persona: false,
        roles: new Set(result.roles.filter((r) => !r.problem).map((r) => r.role)),
        skills: new Set(result.skills.filter((s) => !s.exists).map((s) => s.name)),
        schedules: new Set(result.schedules.filter((s) => !s.exists).map((s) => s.name)),
      });
    } catch (err) {
      setError(message(err, 'Could not read that package'));
    } finally {
      setBusy(false);
    }
  };

  const install = async () => {
    if (!preview) return;
    setError('');
    setBusy(true);
    try {
      setDone(await api.post<Installed>('/agent-packages/install', {
        package: text,
        contentHash: preview.contentHash,
        persona: picks.persona,
        roles: [...picks.roles],
        skills: [...picks.skills],
        schedules: [...picks.schedules],
      }));
      for (const key of ['skills', 'roles', 'skill-usage']) void queryClient.invalidateQueries({ queryKey: [key] });
    } catch (err) {
      setError(message(err, 'Could not install the package'));
    } finally {
      setBusy(false);
    }
  };

  const count = picks.roles.size + picks.skills.size + picks.schedules.size + (picks.persona ? 1 : 0);

  if (done) {
    const { installed, skipped, tryIt } = done;
    const added = [
      ...installed.roles.map((n) => `Role ${n}`),
      ...installed.skills.map((n) => `Skill ${n}`),
      ...installed.schedules.map((n) => `Schedule ${n} (off)`),
      ...(installed.persona ? ['Persona'] : []),
    ];
    return (
      <div role="status" className="space-y-3 text-sm">
        <p className="text-on-surface">{added.length ? `Installed: ${added.join(', ')}.` : 'Nothing was installed.'}</p>
        {skipped.map((s) => <p key={`${s.kind}:${s.name}`} className="text-on-surface-variant">Left out {s.kind} {s.name}: {s.why}</p>)}
        {installed.schedules.length > 0 && (
          <p className="text-on-surface-variant">
            Nothing runs yet. Set the time and switch each schedule on in <Link href="/hooks" className="text-primary underline">Hooks &amp; schedules</Link>.
          </p>
        )}
        {tryIt.length > 0 && (
          <Section title="Try it first" note="Each opens a new chat with the task written out. Nothing is sent until you send it.">
            {tryIt.map((task) => <Link key={task} href={promptHref(task)} className="block rounded-lg border border-outline-variant/40 p-3 hover:border-primary/60">{task}</Link>)}
          </Section>
        )}
      </div>
    );
  }

  return (
    <div className="space-y-4">
      {error && <div role="alert" className="text-sm text-error bg-error-container/60 rounded-lg px-3 py-2">{error}</div>}
      <label className="block text-sm text-on-surface-variant">
        Package file (.json)
        <input type="file" accept=".json,application/json" className="block mt-1 text-sm"
          onChange={(e) => { const file = e.target.files?.[0]; if (file) void file.text().then(change); }} />
      </label>
      <textarea value={text} onChange={(e) => change(e.target.value)} rows={preview ? 2 : 6} aria-label="Package JSON"
        placeholder="…or paste the package here" className={cn(field, 'font-mono')} />
      {!preview && (
        <div className="flex justify-end">
          <button type="button" className={primary} disabled={busy || !text.trim()} onClick={() => void review()}>
            {busy ? <Loader2 className="w-4 h-4 animate-spin" /> : 'Review'}
          </button>
        </div>
      )}
      {preview && (
        <>
          <div>
            <p className="text-base font-semibold text-on-surface">{preview.name}</p>
            <p className="text-sm text-on-surface-variant">{preview.description}</p>
          </div>
          <Warnings findings={preview.findings} />
          {preview.persona && (
            <Section title="Persona">
              <Pick label={`Call the assistant ${preview.persona.name}`} checked={picks.persona}
                onChange={(on) => setPicks({ ...picks, persona: on })}>
                <p className="text-xs text-on-surface-variant">
                  Replaces your assistant&apos;s name{preview.persona.tone ? `, tone (${preview.persona.tone})` : ''}{preview.persona.narration ? ` and narration (${preview.persona.narration})` : ''}.
                </p>
              </Pick>
            </Section>
          )}
          {preview.roles.length > 0 && (
            <Section title="Roles" note="A role is available to everyone on this Octipus.">
              {preview.roles.map((role) => (
                <Pick key={role.role} label={role.displayName || role.role} checked={picks.roles.has(role.role)} disabled={!!role.problem}
                  onChange={(on) => setPicks({ ...picks, roles: toggled(picks.roles, role.role, on) })}>
                  <p className="text-xs text-on-surface-variant">{roleDetails(role)}</p>
                  {role.problem && <p className="text-xs text-error">{role.problem}</p>}
                  <Full summary="Instructions" text={[role.systemPromptTemplate, ...(role.criticalRules ?? []).map((r) => `- ${r}`)].join('\n')} />
                </Pick>
              ))}
            </Section>
          )}
          {preview.skills.length > 0 && (
            <Section title="Skills" note="A skill is prompt text that steers your agents.">
              {preview.skills.map((skill) => (
                <Pick key={skill.name} label={skill.name} checked={picks.skills.has(skill.name)} disabled={skill.exists}
                  onChange={(on) => setPicks({ ...picks, skills: toggled(picks.skills, skill.name, on) })}>
                  <p className="text-xs text-on-surface-variant">
                    {skill.description}{skill.roles?.length ? ` · Used by ${skill.roles.join(', ')}` : ''}
                  </p>
                  {skill.exists && <p className="text-xs text-on-surface-variant">You already have a skill with this name; it is kept.</p>}
                  <Full summary="Text" text={skillText(skill)} />
                </Pick>
              ))}
            </Section>
          )}
          {preview.schedules.length > 0 && (
            <Section title="Schedules" note="Installed switched off. Each runs an agent with this task once you switch it on.">
              {preview.schedules.map((s) => (
                <Pick key={s.name} label={s.name} checked={picks.schedules.has(s.name)} disabled={s.exists}
                  onChange={(on) => setPicks({ ...picks, schedules: toggled(picks.schedules, s.name, on) })}>
                  <p className="text-xs text-on-surface-variant">{s.cron} ({s.timezone || 'UTC'}){s.exists ? ' · You already have a schedule with this name' : ''}</p>
                  <Full summary="Task" text={s.prompt} />
                </Pick>
              ))}
            </Section>
          )}
          {preview.connectors.length > 0 && (
            <Section title="Needs these connectors" note="A package connects nothing. Add them under MCP servers yourself.">
              {preview.connectors.map((c) => (
                <div key={c.url} className="rounded-lg bg-surface-container-low p-3 text-xs text-on-surface-variant break-all">
                  <p className="text-sm text-on-surface">{c.name}{c.configured === null ? '' : c.configured ? ' · set up' : ' · not set up'}</p>
                  <p>{c.url}</p>
                  {c.why && <p>{c.why}</p>}
                </div>
              ))}
            </Section>
          )}
          {preview.tryIt.length > 0 && (
            <Section title="Sample tasks">
              <ul className="text-xs text-on-surface-variant list-disc pl-4">{preview.tryIt.map((t) => <li key={t}>{t}</li>)}</ul>
            </Section>
          )}
          <div className="flex justify-end">
            <button type="button" className={primary} disabled={busy || count === 0} onClick={() => void install()}>
              {busy ? <Loader2 className="w-4 h-4 animate-spin" /> : `Install ${count} ${count === 1 ? 'item' : 'items'}`}
            </button>
          </div>
        </>
      )}
    </div>
  );
}

interface Hook { id: string; name: string; trigger: string; action: string; triggerConfig?: { cronExpression?: string; watch?: unknown } }
interface Role { role: string; displayName?: string | null; isSystem: boolean; loaded?: boolean }

function Choices({ title, items, chosen, onChange }: {
  title: string; items: Array<{ id: string; label: string }>; chosen: Set<string>; onChange: (next: Set<string>) => void;
}) {
  if (items.length === 0) return null;
  return (
    <fieldset className="space-y-1">
      <legend className="text-sm font-semibold text-on-surface">{title}</legend>
      <div className="max-h-32 overflow-y-auto space-y-0.5">
        {items.map((item) => (
          <label key={item.id} className="flex items-center gap-2 text-sm text-on-surface-variant">
            <input type="checkbox" checked={chosen.has(item.id)} onChange={(e) => onChange(toggled(chosen, item.id, e.target.checked))} />
            {item.label}
          </label>
        ))}
      </div>
    </fieldset>
  );
}

function Export({ skills, isAdmin }: { skills: ExportableSkill[]; isAdmin: boolean }) {
  const roles = useQuery({ queryKey: ['roles', 'export'], enabled: isAdmin, queryFn: () => api.get<{ roles: Role[] }>('/roles') });
  const hooks = useQuery({ queryKey: ['hooks', 'export'], queryFn: () => api.get<{ hooks: Hook[] }>('/hooks') });
  const [name, setName] = useState('');
  const [description, setDescription] = useState('');
  const [persona, setPersona] = useState(false);
  const [chosenRoles, setRoles] = useState<Set<string>>(new Set());
  const [chosenSkills, setSkills] = useState<Set<string>>(new Set());
  const [chosenSchedules, setSchedules] = useState<Set<string>>(new Set());
  const [chosenConnectors, setConnectors] = useState<Set<string>>(new Set());
  const [tryIt, setTryIt] = useState('');
  const [result, setResult] = useState<{ package: unknown; findings: Finding[] } | null>(null);
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);

  const build = async () => {
    setError('');
    setResult(null);
    setBusy(true);
    try {
      setResult(await api.post<{ package: unknown; findings: Finding[] }>('/agent-packages/export', {
        name: name.trim(),
        description: description.trim(),
        persona,
        roles: [...chosenRoles],
        skills: [...chosenSkills],
        schedules: [...chosenSchedules],
        connectors: catalog.filter((c) => chosenConnectors.has(c.id)).map((c) => ({ name: c.name, url: c.url })),
        tryIt: tryIt.split('\n').map((line) => line.trim()).filter(Boolean),
      }));
    } catch (err) {
      setError(message(err, 'Could not build the package'));
    } finally {
      setBusy(false);
    }
  };

  const download = () => {
    const url = URL.createObjectURL(new Blob([`${JSON.stringify(result?.package, null, 2)}\n`], { type: 'application/json' }));
    const link = document.createElement('a');
    link.href = url;
    link.download = `${name.trim().replace(/[^a-zA-Z0-9_-]+/g, '_') || 'agent'}.agent.json`;
    link.click();
    URL.revokeObjectURL(url);
  };

  return (
    // Any change makes the built package stale.
    <div className="space-y-4" onChange={() => setResult(null)}>
      {error && <div role="alert" className="text-sm text-error bg-error-container/60 rounded-lg px-3 py-2">{error}</div>}
      <p className="text-sm text-on-surface-variant">
        No memory, conversations, keys or connections leave with a package: only what you pick here.
      </p>
      <input value={name} onChange={(e) => setName(e.target.value)} aria-label="Package name" placeholder="Name" maxLength={80} className={field} />
      <input value={description} onChange={(e) => setDescription(e.target.value)} aria-label="Package description" placeholder="What it is for" maxLength={500} className={field} />
      <label className="flex items-center gap-2 text-sm text-on-surface-variant">
        <input type="checkbox" checked={persona} onChange={(e) => setPersona(e.target.checked)} />
        My assistant&apos;s name, tone and narration
      </label>
      <Choices title="Roles" chosen={chosenRoles} onChange={setRoles}
        items={(roles.data?.roles ?? []).filter((r) => !r.isSystem && r.loaded !== false).map((r) => ({ id: r.role, label: r.displayName || r.role }))} />
      <Choices title="Skills" chosen={chosenSkills} onChange={setSkills}
        items={skills.filter((s) => !s.mounted).map((s) => ({ id: s.id, label: s.name }))} />
      <Choices title="Schedules" chosen={chosenSchedules} onChange={setSchedules}
        items={(hooks.data?.hooks ?? [])
          .filter((h) => h.trigger === 'schedule' && h.action === 'spawn_agent' && h.triggerConfig?.cronExpression && !h.triggerConfig.watch)
          .map((h) => ({ id: h.id, label: h.name }))} />
      <Choices title="Connectors it needs" chosen={chosenConnectors} onChange={setConnectors}
        items={catalog.map((c) => ({ id: c.id, label: c.name }))} />
      <textarea value={tryIt} onChange={(e) => setTryIt(e.target.value)} rows={2} aria-label="Sample tasks"
        placeholder="Sample tasks to try it with, one per line (up to 5)" className={field} />
      {result ? (
        <>
          <Warnings findings={result.findings} />
          <Full summary="Read the file" text={JSON.stringify(result.package, null, 2)} />
          <div className="flex justify-end">
            <button type="button" className={primary} onClick={download}>
              {result.findings.length ? 'Download anyway' : 'Download'}
            </button>
          </div>
        </>
      ) : (
        <div className="flex justify-end">
          <button type="button" className={primary} disabled={busy || !name.trim()} onClick={() => void build()}>
            {busy ? <Loader2 className="w-4 h-4 animate-spin" /> : 'Build package'}
          </button>
        </div>
      )}
    </div>
  );
}

export function AgentPackageDialog({ skills, isAdmin, onClose }: { skills: ExportableSkill[]; isAdmin: boolean; onClose: () => void }) {
  const [tab, setTab] = useState<'install' | 'export'>('install');
  return (
    <Portal>
      <div className="fixed inset-0 bg-black/50 flex items-center justify-center z-50">
        <div role="dialog" aria-label="Agent packages" className="bg-surface-container rounded-xl shadow-xl w-full max-w-3xl mx-4 max-h-[90vh] flex flex-col">
          <div className="flex items-center justify-between p-4 border-b border-outline-variant/10">
            <h2 className="text-lg font-semibold text-on-surface">Agent packages</h2>
            <button type="button" onClick={onClose} aria-label="Close" className="text-on-surface-variant hover:text-on-surface cursor-pointer">
              <X className="w-5 h-5" />
            </button>
          </div>
          <div className="p-4 space-y-4 overflow-y-auto">
            <div className="flex gap-1.5" role="tablist">
              {(['install', 'export'] as const).map((t) => (
                <button key={t} type="button" role="tab" aria-selected={tab === t} onClick={() => setTab(t)}
                  className={cn('px-3 py-1.5 rounded-lg text-xs font-medium cursor-pointer', tab === t ? 'bg-primary text-on-primary' : 'bg-surface-container-high text-on-surface-variant')}>
                  {t === 'install' ? 'Install one' : 'Share yours'}
                </button>
              ))}
            </div>
            {tab === 'install' ? <Install /> : <Export skills={skills} isAdmin={isAdmin} />}
          </div>
        </div>
      </div>
    </Portal>
  );
}
