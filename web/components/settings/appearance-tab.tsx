'use client';
import { useState } from 'react';
import { type ThemePreference, useTheme } from '@/lib/theme';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { characters, useDesktopCompanion } from '@/components/desktop/companion';
import Link from 'next/link';
import { CompanionSupervisionSwitch } from '@/components/desktop/companion-supervision-switch';
import { useAuth } from '@/lib/auth-context';
import { useWorkspace } from '@/lib/workspace-context';

export function AppearanceTab() {
  const { preference, setTheme } = useTheme();
  const [error, setError] = useState('');
  const { layout, setLayout } = useWorkspaceLayout();
  const companion = useDesktopCompanion();
  const { user } = useAuth();
  const { activeWorkspace } = useWorkspace();
  const companionScope = user && activeWorkspace?.kind === 'personal' ? `${user.id}/${activeWorkspace.id}` : null;
  return <div className="space-y-4">
    <h2>Appearance</h2>
    <p className="text-sm text-on-surface-variant">Choose a comfortable workspace. Your choice is saved in this browser and also applies to the sign-in screen.</p>
    <label className="block text-sm" htmlFor="workspace-theme">Color theme</label>
    <select id="workspace-theme" className="bg-surface-container-high border border-outline-variant text-on-surface p-3" value={preference} onChange={event => {
      try { setTheme(event.target.value as ThemePreference); setError(''); }
      catch { setError('Could not save your theme. Check whether browser storage is enabled.'); }
    }}>
      <option value="system">Follow device</option><option value="dark">Dark</option><option value="light">Light</option>
    </select>
    <label className="block text-sm" htmlFor="workspace-layout">Workspace layout</label>
    <select id="workspace-layout" className="bg-surface-container-high border border-outline-variant text-on-surface p-3" value={layout}
      onChange={event => {
        try { setLayout(event.target.value === 'desktop' ? 'desktop' : 'classic'); setError(''); }
        catch { setError('Could not save your layout. Check whether browser storage is enabled.'); }
      }}>
      <option value="classic">Classic sidebar</option>
      <option value="desktop">Desktop preview</option>
    </select>
    {layout === 'desktop' && <fieldset className="space-y-3 rounded-xl border border-outline-variant p-4">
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
      <Link href="/companion" className="text-sm text-primary underline">Background supervision settings</Link>
      {companionScope && activeWorkspace && user && <CompanionSupervisionSwitch key={companionScope} workspaceId={activeWorkspace.id} userId={user.id} />}
    </fieldset>}
    {error && <p role="alert" className="text-error text-sm">{error}</p>}
  </div>;
}
