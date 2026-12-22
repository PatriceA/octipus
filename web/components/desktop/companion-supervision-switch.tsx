import { useQueryClient } from '@tanstack/react-query';
import { useRef, useState } from 'react';
import { z } from 'zod';
import { companionSettingsSchema } from '../../../src/shared/companion-supervision';
import { api } from '@/lib/api';
import { useDesktopCompanion } from './companion';

// Validate that the API returned an acknowledged settings revision before
// applying the device half of the operation.
const settingsView = companionSettingsSchema.extend({
  enabled: z.boolean(),
  settingsId: z.string().nullable().optional(),
  supervisorSessionId: z.string().nullable(),
  revision: z.number().int().nonnegative(),
}).strip();

export function CompanionSupervisionSwitch({ workspaceId, userId }: { workspaceId: string; userId: string }) {
  const scope = `${userId}/${workspaceId}`;
  const off = useDesktopCompanion(state => !!state.disabledWorkspaces[scope]);
  const setOff = useDesktopCompanion(state => state.setWorkspaceDisabled);
  const setShown = useDesktopCompanion(state => state.setShown);
  const queryClient = useQueryClient();
  const busyRef = useRef(false);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState('');
  const [error, setError] = useState('');

  async function turnOff() {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    setError('');
    setMessage('');
    const queryKey = ['companion-settings', workspaceId];
    const token = api.getToken();
    const inScope = () => api.getWorkspaceId() === workspaceId && api.getToken() === token;

    try {
      const current = settingsView.parse(await api.get('/companion/settings'));
      if (!inScope()) return;
      if (current.enabled) {
        const { revision, supervisorSessionId: _session, settingsId: _id, ...settings } = current;
        const saved = settingsView.parse(await api.put('/companion/settings', {
          expectedRevision: revision,
          settings: { ...companionSettingsSchema.parse(settings), enabled: false },
        }));
        if (saved.enabled || saved.revision <= revision) throw new Error('The server did not confirm that supervision was disabled.');
        if (inScope()) {
          await queryClient.cancelQueries({ queryKey, exact: true });
          if (inScope()) queryClient.setQueryData(queryKey, saved);
        }
      }
      setOff(scope, true);
      setMessage('Desktop companion is off here. Background supervision is off for this workspace.');
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  }

  return <section className="space-y-2 border-t border-outline-variant pt-3" aria-label="Companion supervision">
    <p className="text-sm text-on-surface-variant">
      Turning off the companion hides it here and disables background supervision for this workspace. Work already underway may finish.
    </p>
    <button type="button" className="rounded-lg border border-outline-variant px-3 py-2 text-sm" disabled={busy}
      onClick={() => {
        if (!off) { void turnOff(); return; }
        setOff(scope, false);
        setShown(true);
        setError('');
        setMessage('The desktop companion is visible again. To restore background supervision, open its settings.');
      }}>
      {busy ? 'Turning off companion…' : off ? 'Restore desktop companion' : 'Turn off companion and supervision'}
    </button>
    {message && <p role="status" className="text-sm">{message}</p>}
    {error && <p role="alert" className="text-sm text-error">{error}</p>}
  </section>;
}
