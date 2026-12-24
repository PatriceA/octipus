'use client';

import { useQueryClient } from '@tanstack/react-query';
import Link from 'next/link';
import { useId } from 'react';
import { useAuth } from '@/lib/auth-context';
import { modulesKey, type ProtectionStatus } from '@/lib/modules';
import { useSettingActions } from './setting-field';

/**
 * What protection levels use, under their entry in Settings → Modules: the
 * local model that answers for protected content, and whether confidential
 * content may go to an external model once that model anonymized it.
 */
export function ProtectionSettings({ status, on }: { status: ProtectionStatus; on: boolean }) {
  const id = useId();
  const qc = useQueryClient();
  const { user } = useAuth();
  const { saving, error, handleSave } = useSettingActions();
  const save = async (key: string, value: unknown) => {
    await handleSave(key, value);
    await qc.invalidateQueries({ queryKey: modulesKey });
  };
  if (status.missing) {
    return (
      <p className="text-[11px] text-error pl-6">
        {on && 'Confidential content is refused until this is fixed. '}{status.missing}{' '}
        <Link href="/models" className="underline">Open Models</Link>
      </p>
    );
  }
  const locked = !user?.isAdmin || saving !== null;
  return (
    <div className="pl-6 pt-1 space-y-2 text-[11px] text-on-surface-variant" data-testid="protection-settings">
      <div className="space-y-1">
        <label htmlFor={`${id}-model`} className="block text-on-surface">Local model for protected content</label>
        <select id={`${id}-model`} value={status.preferred ?? ''} disabled={locked}
          onChange={event => void save('protection.localModel', event.target.value)}
          className="w-full max-w-md rounded-xs border border-outline-variant/40 bg-surface-container-high px-2 py-1 text-on-surface">
          <option value="">Automatic{status.preferred ? '' : ` (now ${status.localModel})`}</option>
          {status.preferred && !status.localModels.includes(status.preferred) && (
            <option value={status.preferred}>{status.preferred} (not available, {status.localModel} is used)</option>
          )}
          {status.localModels.map(name => <option key={name} value={name}>{name}</option>)}
        </select>
        <p>Automatic takes the default model when it is local, else the first local model by priority.</p>
      </div>
      <fieldset disabled={locked} className="space-y-1">
        <legend className="text-on-surface">Confidential content (personal data)</legend>
        <label className="flex items-start gap-2">
          <input type="radio" name={`${id}-confidential`} className="mt-0.5 accent-primary" checked={!status.externalConfidential}
            onChange={() => void save('protection.remoteAtLevel3', false)} />
          <span>Stays local: {status.localModel} answers itself.</span>
        </label>
        <label className="flex items-start gap-2">
          <input type="radio" name={`${id}-confidential`} className="mt-0.5 accent-primary" checked={status.externalConfidential}
            onChange={() => void save('protection.remoteAtLevel3', true)} />
          <span>
            Anonymize, then use the external model: {status.localModel} replaces names and other identifying details, the
            chat&apos;s API model answers, and the real ones are put back. A detail the local model misses leaves this install.
            Images and CLI agents are not covered; they stay local.
          </span>
        </label>
      </fieldset>
      <p>Strictly confidential content always stays on {status.localModel}.</p>
      {error && <p role="alert" className="text-error">! {error}</p>}
    </div>
  );
}
