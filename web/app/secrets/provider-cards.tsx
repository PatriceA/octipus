'use client';

import { CheckCircle, Plus, Search } from 'lucide-react';
import { useRef, useState } from 'react';
import { api } from '@/lib/api';
import { PROVIDER_KEY_GROUPS, type VaultKeyGroup } from '@/lib/vault-config';

interface ProviderCardsProps {
  statuses: Record<string, boolean>;
  onStatusChange: () => void;
  groups?: VaultKeyGroup[];
}

const action = 'px-3 py-2 text-sm font-medium text-primary rounded-lg hover:bg-surface-container-high disabled:opacity-50';

export function ProviderCards({ statuses, onStatusChange, groups = PROVIDER_KEY_GROUPS }: ProviderCardsProps) {
  const providers = groups === PROVIDER_KEY_GROUPS;
  const entries = groups.flatMap(group => group.keys.map(key => ({
    ...key, title: providers ? key.label : `${group.title} · ${key.label}`, description: group.description,
  })));
  const saved = entries.filter(key => statuses[key.vaultName]);
  const [picker, setPicker] = useState(false);
  const [query, setQuery] = useState('');
  const [editing, setEditing] = useState('');
  const [busy, setBusy] = useState('');
  const [message, setMessage] = useState('');
  const [error, setError] = useState('');
  const trigger = useRef<HTMLButtonElement | null>(null);
  const selected = entries.find(key => key.vaultName === editing);
  const matches = entries.filter(key => !statuses[key.vaultName] && key.title.toLowerCase().includes(query.trim().toLowerCase()));

  function reset() {
    setPicker(false);
    setQuery('');
    setEditing('');
    setMessage('');
    setError('');
  }

  function cancel() {
    if (busy) return;
    reset();
    requestAnimationFrame(() => trigger.current?.focus());
  }

  async function save(form: HTMLFormElement) {
    const value = new FormData(form).get('credential');
    if (!selected || busy || typeof value !== 'string' || !value.trim()) return;
    setBusy(editing);
    setError('');
    try {
      if (selected.settingsKey) {
        await api.put(`/settings/${selected.settingsKey}`, { value });
      } else {
        await api.post('/vault', {
          name: selected.vaultName, value, credentialType: 'api_key',
          description: `${selected.label} API Key`, tags: ['provider'], systemLevel: true,
        });
      }
      form.reset();
      reset();
      setMessage(`${selected.title} saved.${providers ? '' : ' Restart the server to apply the change.'}`);
      onStatusChange();
      requestAnimationFrame(() => trigger.current?.focus());
    } catch {
      setError('Could not save this credential. Check your administrator access and try again.');
    } finally {
      setBusy('');
    }
  }

  async function testConnection(key: typeof entries[number]) {
    reset();
    setBusy(key.vaultName);
    try {
      const known = await api.get<{ models: string[] }>(`/models/providers/${key.testProvider}/known`);
      const modelId = known.models?.[0];
      if (!modelId) {
        setError(`No model available to test ${key.title}. Check the key and available models.`);
        return;
      }
      const result = await api.post<{ success: boolean }>('/models/test', { provider: key.testProvider, modelId });
      if (result.success) setMessage(`${key.title} connected.`);
      else setError(`${key.title} test failed. Check the key and access to ${modelId}.`);
    } catch {
      setError(`Could not test ${key.title}. Check your access and connection.`);
    } finally {
      setBusy('');
    }
  }

  return (
    <div className="rounded-xl border border-outline-variant/50 text-sm overflow-hidden"
      onKeyDown={event => { if (event.key === 'Escape' && (picker || selected)) cancel(); }}>
      <div className="flex items-center justify-between flex-wrap gap-1 px-3 py-1 bg-surface-container-low">
        <span className="text-on-surface-variant">{saved.length} saved · Shared across this server</span>
        {saved.length < entries.length && <button className={action} disabled={!!busy || !!selected}
          aria-expanded={picker} onClick={event => {
            trigger.current = event.currentTarget;
            reset();
            setPicker(!picker);
          }}>
          {picker ? 'Close picker' : <><Plus className="size-4 inline" /> Add connection</>}
        </button>}
      </div>
      {picker && <div className="p-3 space-y-2 border-b border-outline-variant/40">
        <label className="flex items-center gap-2 bg-surface-container rounded-lg px-3">
          <Search className="size-4" />
          <input autoFocus type="search" aria-label="Find connection" placeholder={providers ? 'Find a provider…' : 'Find a channel or token…'}
            value={query} onChange={event => setQuery(event.target.value)} className="py-2 min-w-0 flex-1" />
        </label>
        <div className="max-h-48 overflow-y-auto grid grid-cols-1 sm:grid-cols-2">
          {matches.map(key => <button key={key.vaultName} className={`${action} text-left`}
            onClick={() => { reset(); setEditing(key.vaultName); }}>{key.title}</button>)}
          {!matches.length && <p role="status">No matching connections.</p>}
        </div>
      </div>}
      {selected && <form key={editing} className="p-3 space-y-2 bg-surface-container-low"
        onSubmit={event => { event.preventDefault(); void save(event.currentTarget); }}>
        <label className="font-semibold" htmlFor={editing}>{statuses[editing] ? 'Replace' : 'Add'} {selected.title} credential</label>
        <p id={editing + '-help'} className="text-on-surface-variant">{selected.description}</p>
        <div className="flex flex-wrap gap-2">
          <input autoFocus required pattern=".*\S.*" type="password" autoComplete="new-password" spellCheck={false}
            name="credential" id={editing} aria-describedby={editing + '-help'} readOnly={!!busy}
            placeholder={selected.placeholder || 'Paste credential'} className="bg-surface-container-high rounded-lg px-3 py-2 min-w-0 w-full sm:flex-1" />
          <button type="submit" disabled={!!busy} className="px-4 py-2 bg-primary text-on-primary rounded-lg">
            {busy ? 'Saving…' : statuses[editing] ? 'Save replacement' : 'Save'}
          </button>
          <button type="button" disabled={!!busy} onClick={cancel} className={action}>Cancel</button>
        </div>
      </form>}
      {error && <p role="alert" className="p-3 text-error">{error}</p>}
      {message && <p role="status" className="p-3 text-on-surface">{message}</p>}
      {saved.map(key => <div key={key.vaultName} className="flex flex-wrap items-center gap-1 px-3 py-1 border-t border-outline-variant/30">
        <span className="flex items-center gap-2 mr-auto"><CheckCircle aria-label="Saved" className="size-4 text-primary shrink-0" />{key.title}</span>
        {key.testProvider && <button className={action} disabled={!!busy || !!selected} aria-label={`Test connection to ${key.title}`}
          onClick={() => testConnection(key)}>{busy === key.vaultName && !selected ? 'Testing…' : 'Test connection'}</button>}
        <button className={action} disabled={!!busy || !!selected} aria-label={`Replace ${key.title}`}
          onClick={event => { trigger.current = event.currentTarget; reset(); setEditing(key.vaultName); }}>Replace</button>
      </div>)}
    </div>
  );
}
