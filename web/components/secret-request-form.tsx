'use client';

import { useState } from 'react';
import type { SecretRequest } from '../../src/shared/gateway-protocol';
import { api } from '@/lib/api';

/**
 * An agent asks for a secret. The value goes to the vault with its own
 * request, never through the chat; the agent only hears that it is stored.
 */
export function SecretRequestForm({ requestId, secret, onDeny }: {
  requestId: string;
  secret: SecretRequest;
  onDeny: () => void;
}) {
  const [value, setValue] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const { connection } = secret;
  const save = async (connect: boolean) => {
    if (!value.trim() || busy) return;
    setBusy(true);
    setError('');
    try {
      // `approval.resolved` takes the card away.
      await api.post(`/api/chat/approvals/${requestId}/secret`, { value, connect });
      setValue('');
    } catch (err) {
      setError(err instanceof Error ? err.message : 'The secret could not be saved');
    } finally {
      setBusy(false);
    }
  };
  const quiet = 'px-3 py-2 rounded-xs border border-outline-variant text-sm disabled:opacity-50';
  return (
    <form className="p-4 space-y-3 max-h-[70vh] overflow-y-auto" onSubmit={event => { event.preventDefault(); if (!connection) void save(false); }}>
      <h2 className="text-sm font-semibold text-warning">An agent asks for a secret</h2>
      <p className="text-sm whitespace-pre-wrap break-words">{secret.reason}</p>
      <label className="block text-sm">
        <span className="font-mono break-all">{secret.name}</span>
        <input type="password" autoComplete="new-password" value={value} disabled={busy} onChange={event => setValue(event.target.value)}
          className="mt-1 block w-full rounded-xs border border-outline-variant bg-surface-container-low p-2" />
      </label>
      <p className="text-xs text-on-surface-variant">
        {secret.replaces ? 'This replaces the value in your vault. ' : 'It is saved in your vault. '}
        The agent does not see it.
      </p>
      {connection && <div className="rounded-xs border border-outline-variant p-3 text-sm space-y-1">
        <p>The agent also asks to use it for this API:</p>
        <p className="font-mono font-semibold break-all">{connection.origin}{connection.pathPrefix}</p>
        <p className="text-on-surface-variant">Your agents could send {connection.methods.join(', ')} requests there as “{connection.id}”. Check the address: the secret is sent to it.</p>
      </div>}
      {error && <p role="alert" className="text-sm text-error">{error}</p>}
      <div className="flex flex-wrap gap-2">
        {connection && <button type="button" disabled={!value.trim() || busy} onClick={() => void save(true)}
          className="px-3 py-2 rounded-xs bg-primary text-on-primary text-sm font-semibold disabled:opacity-50">Save and allow this API</button>}
        <button type={connection ? 'button' : 'submit'} disabled={!value.trim() || busy} onClick={connection ? () => void save(false) : undefined}
          className={connection ? quiet : 'px-3 py-2 rounded-xs bg-primary text-on-primary text-sm font-semibold disabled:opacity-50'}>{connection ? 'Only save' : 'Save'}</button>
        <button type="button" disabled={busy} onClick={onDeny} className={quiet}>Decline</button>
      </div>
    </form>
  );
}
