'use client';
import Link from 'next/link';
import { useQuery } from '@tanstack/react-query';
import { characters, useDesktopCompanion } from './desktop-presence-store';
import { CompanionAvatar } from './companion-avatar';
import { api } from '@/lib/api';
import type { CompanionAppearance } from '../../../src/shared/companion';
import { CompanionSupervisionSwitch } from '@/components/desktop/companion-supervision-switch';
import { useAuth } from '@/lib/auth-context';
import { useWorkspace } from '@/lib/workspace-context';

export function DesktopPresenceControls() {
  const companion = useDesktopCompanion();
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const { data: persona } = useQuery({
    queryKey: ['persona', 'me'],
    queryFn: () => api.get<{ appearance?: CompanionAppearance }>('/persona'),
    enabled: !!user,
  });
  const companionScope = user && activeWorkspace?.kind === 'personal' ? `${user.id}/${activeWorkspace.id}` : null;
  return <fieldset className="space-y-3 rounded-xl border border-outline-variant p-4">
      <legend>Desktop companion</legend>
      <label className="flex items-center gap-2 text-sm">
        <input type="checkbox" checked={companion.shown && !(companionScope && companion.disabledWorkspaces[companionScope])}
          disabled={!!(companionScope && companion.disabledWorkspaces[companionScope])} onChange={event => companion.setShown(event.target.checked)} />
        Show companion on this device
      </label>
      <label className="flex items-center gap-2 text-sm">
        <input type="checkbox" checked={companion.updates} onChange={event => companion.setUpdates(event.target.checked)} />
        Show session updates in companion
      </label>
      <label className="flex items-center gap-2 text-sm">
        <input type="checkbox" checked={companion.motion} onChange={event => companion.setMotion(event.target.checked)} />
        Animate companion
      </label>
      <fieldset className="space-y-2">
        <legend className="text-sm">Character on this device</legend>
        <div className="grid grid-cols-2 gap-2 sm:grid-cols-4">
          {(['account', ...characters] as const).map(character => (
            <label key={character} className="studio-character-option">
              <input type="radio" name="studio-companion-character" checked={companion.character === character}
                onChange={() => companion.setCharacter(character)} />
              <CompanionAvatar own character={character} appearance={persona?.appearance} size={44} />
              <span>{character === 'account' ? 'Saved appearance' : character[0].toUpperCase() + character.slice(1)}</span>
            </label>
          ))}
        </div>
        <p className="text-xs text-on-surface-variant">Your device selection applies to your companion here. Shared replies keep their saved appearance.</p>
      </fieldset>
      <button type="button" className="mr-4 text-sm text-primary underline" onClick={companion.resetPosition}>Reset companion position</button>
      {companionScope && activeWorkspace && user && <>
        <Link href="/companion?view=supervision" className="text-sm text-primary underline">Background supervision settings</Link>
        <CompanionSupervisionSwitch key={companionScope} workspaceId={activeWorkspace.id} userId={user.id} />
      </>}
    </fieldset>
}
