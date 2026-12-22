'use client';
import { useState } from 'react';
import { type ThemePreference, useTheme } from '@/lib/theme';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { DesktopPresenceControls } from '@/components/companion/desktop-presence-controls';

export function AppearanceTab() {
  const { preference, setTheme } = useTheme();
  const [error, setError] = useState('');
  const { layout, setLayout, sessionDensity, setSessionDensity } = useWorkspaceLayout();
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
    {layout === 'desktop' && <>
      <label className="block text-sm" htmlFor="session-list-density">Session list density</label>
      <select id="session-list-density" className="bg-surface-container-high border border-outline-variant text-on-surface p-3" value={sessionDensity}
        onChange={event => {
          try { setSessionDensity(event.target.value === 'compact' ? 'compact' : 'comfortable'); setError(''); }
          catch { setError('Could not save your session list density. Check whether browser storage is enabled.'); }
        }}>
        <option value="comfortable">Comfortable</option><option value="compact">Compact</option>
      </select>
      <DesktopPresenceControls />
    </>}
    {error && <p role="alert" className="text-error text-sm">{error}</p>}
  </div>;
}
