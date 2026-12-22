'use client';
import Link from 'next/link';
import { characters, useDesktopCompanion } from '@/components/desktop/companion';
import { CompanionSupervisionSwitch } from '@/components/desktop/companion-supervision-switch';
import { useAuth } from '@/lib/auth-context';
import { useWorkspace } from '@/lib/workspace-context';

export function DesktopPresenceControls() {
  const companion = useDesktopCompanion();
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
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
      <label className="block text-sm">Character
        <select className="ml-2 rounded-lg border border-outline-variant bg-surface-container-high p-2"
          value={companion.character} onChange={event => {
            const character = characters.find(item => item === event.target.value);
            if (character) companion.setCharacter(character);
          }}>
          {characters.map(character => <option key={character} value={character}>{character[0].toUpperCase() + character.slice(1)}</option>)}
        </select>
      </label>
      <button type="button" className="mr-4 text-sm text-primary underline" onClick={companion.resetPosition}>Reset companion position</button>
      {companionScope && activeWorkspace && user && <>
        <Link href="/companion?view=supervision" className="text-sm text-primary underline">Background supervision settings</Link>
        <CompanionSupervisionSwitch key={companionScope} workspaceId={activeWorkspace.id} userId={user.id} />
      </>}
    </fieldset>
}
