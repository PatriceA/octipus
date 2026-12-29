'use client';
import Link from 'next/link';
import { WorkspaceLink } from '@/components/desktop/session-link';
import { useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { api } from '@/lib/api';
import { COMPANION_TOKEN_LIMITS, type CompanionSettingsInput } from '../../../src/shared/companion-supervision';
import { runsWithOctipusToolsOnly } from '../../../src/shared/cli-capabilities';

type ModelChoice = { name: string; modelId: string; provider: string; supportsTools: boolean; isEnabled: boolean };
// A CLI qualifies only when every action goes through Octipus tools; its row's
// `supportsTools` (API function calling) stays off.
// A plugin's model serves only the lanes it is bound to.
const canSupervise = (model: ModelChoice) => model.isEnabled && model.provider !== 'plugin' && !/ocr|embed|reasoner|thinking/i.test(model.modelId)
  && (model.provider === 'cli' ? runsWithOctipusToolsOnly(model.modelId) : model.supportsTools);
const choiceLabel = (model: ModelChoice) => model.provider === 'cli' ? `${model.name} · CLI, Octipus tools only` : model.name;
const CLI_NOTE = 'This CLI runs Companion with Octipus tools only. Background check-ins use its login on this server, which every account on this install shares.';
const isCli = (models: ModelChoice[], name: string) => models.some(model => model.name === name && model.provider === 'cli');

type SettingsView = CompanionSettingsInput & { settingsId?: string | null; revision: number; supervisorSessionId: string | null };
export function SupervisionSettings({ workspaceId, models, compact = false }: { compact?: boolean; workspaceId: string; models: ModelChoice[] }) {
  const cache = useQueryClient();
  const query = useQuery({ queryKey: ['companion-settings', workspaceId], queryFn: () => api.get<SettingsView>('/companion/settings') });
  if (!query.data) return <p>{query.error ? query.error.message : 'Loading supervision settings…'}</p>;
  return <SupervisionSettingsForm key={query.data.revision} initial={query.data} models={models} compact={compact} refresh={async () => { await cache.invalidateQueries({ queryKey: ['companion-settings', workspaceId] }); }} />;
}

function SupervisionSettingsForm({ initial, models, compact, refresh }: {
  initial: SettingsView; models: ModelChoice[]; compact: boolean; refresh: () => Promise<void>;
}) {
  const [draft, setDraft] = useState<CompanionSettingsInput>(() => {
    const { settingsId: _settingsId, revision: _revision, supervisorSessionId: _session, ...options } = initial;
    return options;
  });
  const [busy, setBusy] = useState(false), [error, setError] = useState('');
  const field = 'rounded-xs border border-outline-variant bg-surface-container px-3 py-2 text-sm';
  return <form className="space-y-3 rounded-xs border border-outline-variant p-4" aria-label={compact ? "Companion model assignment" : "Supervision settings"} onSubmit={event => {
    event.preventDefault(); setBusy(true); setError('');
    void api.put<SettingsView>('/companion/settings', { expectedRevision: initial.revision, settings: draft })
      .then(refresh)
      .catch(error => setError((error as Error).message)).finally(() => setBusy(false));
  }}>
    <h2>{compact ? "Companion model" : "Background supervision"}</h2>
    <p className="text-sm text-on-surface-variant">{compact ? "Companion uses its own fixed supervisor model, independently of topic routing." : "Companion checks committed changes while the browser is closed. Observation reports progress; coordination can start and steer sessions; repair uses your approved maintenance runtime."}</p>
    {error && <p role="alert" className="text-error">{error}</p>}
    {!compact && <label className="flex items-center gap-2"><input type="checkbox" checked={draft.enabled} disabled={busy} onChange={event => setDraft({ ...draft, enabled: event.target.checked })} />Enable background supervision</label>}
    <label className="block">Supervisor model <select className={field} value={draft.modelName} required={draft.enabled} disabled={busy} onChange={event => setDraft({ ...draft, modelName: event.target.value })}>
      <option value="">Choose a model</option>{models.filter(canSupervise).map(model => <option key={model.name} value={model.name}>{choiceLabel(model)}</option>)}
    </select></label>
    {isCli(models, draft.modelName) && <p className="text-xs text-on-surface-variant">{CLI_NOTE}</p>}
    {!compact && <><label className="block">Autonomy <select className={field} value={draft.autonomy} disabled={busy} onChange={event => setDraft({ ...draft, autonomy: event.target.value as CompanionSettingsInput['autonomy'] })}>
      <option value="observe">Observe and report</option><option value="coordinate">Coordinate sessions</option><option value="repair">Coordinate and repair</option>
    </select></label>
    <label className="flex items-center gap-2"><input type="checkbox" checked={draft.notifyChats} disabled={busy} onChange={event => setDraft({ ...draft, notifyChats: event.target.checked })} />Also send notices and decisions to my linked chats (Telegram, Slack, Teams, WhatsApp)</label>
    <fieldset className="grid gap-2 sm:grid-cols-2"><legend>Resource limits</legend>
      {(['maxConcurrent','dailyTokenBudget','turnTokenBudget','maxRepairAttempts','quietHoursStart','quietHoursEnd'] as const).map((name,index)=><label key={name} className="block">{['Concurrent supervised sessions','Daily token budget (UTC day)','Tokens per background turn','Repair strategies per incident','Quiet hours start (0–23)','Quiet hours end (0–23)'][index]}<input type="number" className={`${field} block w-full`} value={draft[name]} disabled={busy} min={name.startsWith('quiet')?0:name.includes('Budget')?1000:1} max={name==='maxConcurrent'?8:name==='maxRepairAttempts'?5:name.startsWith('quiet')?23:name==='turnTokenBudget'?COMPANION_TOKEN_LIMITS.turnMax:COMPANION_TOKEN_LIMITS.dailyMax} onChange={event=>setDraft({...draft,[name]:Number(event.target.value)})}/></label>)}
      <label className="block">Quiet-hours timezone<input className={`${field} block w-full`} value={draft.timezone} disabled={busy} onChange={event=>setDraft({...draft,timezone:event.target.value})}/></label>
    </fieldset>
    <p className="text-xs text-on-surface-variant">Direct Companion chats use your normal agent budget. Token limits apply only to background monitoring and coordination. Project sessions and pipelines keep their own budgets. A model call already in progress may finish above its estimate. Quiet hours delay app notifications while authorized background work continues.</p></>}
    <button className={field} disabled={busy}>{compact ? "Save Companion model" : "Save supervision settings"}</button>
    {compact && <Link className="ml-3 text-sm underline" href="/companion?view=supervision">Supervision settings · {draft.enabled ? "Enabled" : "Disabled"}</Link>}
    {initial.supervisorSessionId && <WorkspaceLink className="ml-3 text-sm underline" href={`/chat?session=${initial.supervisorSessionId}`}>Open Companion conversation</WorkspaceLink>}
  </form>;
}

/** The one step to a coordinating Companion: choose its model, then Coordinate. */
export function CompanionSetup({ workspaceId }: { workspaceId: string }) {
  const cache = useQueryClient();
  const settings = useQuery({ queryKey: ['companion-settings', workspaceId], queryFn: () => api.get<SettingsView>('/companion/settings') });
  const models = useQuery({ queryKey: ['models', workspaceId], queryFn: () => api.get<{ models: ModelChoice[] }>('/models') });
  const [choice, setChoice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false), [error, setError] = useState('');
  const choices = (models.data?.models ?? []).filter(canSupervise);
  const saved = settings.data?.modelName ?? '';
  const repair = settings.data?.autonomy === 'repair';
  const modelName = choice ?? (choices.some(model => model.name === saved) ? saved : '');

  async function coordinate() {
    if (!settings.data || !modelName || busy) return;
    const { settingsId: _settingsId, revision, supervisorSessionId: _session, ...options } = settings.data;
    setBusy(true); setError('');
    try {
      await api.put<SettingsView>('/companion/settings', { expectedRevision: revision, settings: { ...options, modelName, enabled: true, autonomy: repair ? 'repair' : 'coordinate' } });
      await cache.invalidateQueries({ queryKey: ['companion-settings', workspaceId] });
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
      // Someone else may have saved first: the next try starts from what is stored.
      void settings.refetch();
    } finally { setBusy(false); }
  }

  return <form className="m-4 space-y-3 rounded-xl border border-outline-variant p-4" aria-labelledby="companion-setup-title" onSubmit={event => { event.preventDefault(); void coordinate(); }}>
    <h3 id="companion-setup-title" className="font-semibold">Let Companion coordinate</h3>
    <p className="text-sm text-on-surface-variant">Companion starts sessions in this workspace for what you ask, follows them and reports back. Your threads work without it.{repair && ' It may also repair, as you allowed before.'}</p>
    {settings.data && <p className="text-sm text-on-surface-variant">Companion also checks in the background, within its limit of {settings.data.dailyTokenBudget.toLocaleString()} tokens a day.</p>}
    {models.isPending && <p role="status" className="text-sm">Loading models…</p>}
    {models.isError && <p role="alert" className="text-sm text-error">Models could not be loaded. {models.error.message} <button type="button" className="underline" onClick={() => void models.refetch()}>Retry</button></p>}
    {models.isSuccess && !choices.length && <p className="text-sm">Companion needs an API or local model that can use tools, or a CLI that runs with Octipus tools only (Antigravity, Copilot, Muse Code, Grok Build). <Link className="text-primary underline" href="/models">Add a model</Link></p>}
    {choices.length > 0 && <label className="block text-sm font-medium">Companion model
      <select className="mt-1 block w-full rounded-lg border border-outline-variant bg-surface-container px-3 py-2 text-sm font-normal" value={modelName} required disabled={busy} onChange={event => setChoice(event.target.value)}>
        <option value="">Choose a model</option>{choices.map(model => <option key={model.name} value={model.name}>{choiceLabel(model)}</option>)}
      </select></label>}
    {isCli(choices, modelName) && <p className="text-xs text-on-surface-variant">{CLI_NOTE}</p>}
    {error && <p role="alert" className="text-sm text-error">{error}</p>}
    <div className="flex flex-wrap items-center gap-3">
      <button className="desk-primary" disabled={busy || !modelName}>{busy ? 'Saving…' : repair ? 'Coordinate and repair' : 'Coordinate'}</button>
      <Link className="text-sm text-primary" href="/companion?view=supervision">All supervision settings</Link>
    </div>
  </form>;
}
