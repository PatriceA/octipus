'use client';
import { useId, useState } from 'react';
import { Check } from 'lucide-react';
import { designs, setDesign, type ThemePreference, useTheme } from '@/lib/theme';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { DesktopPresenceControls } from '@/components/companion/desktop-presence-controls';

export function AppearanceTab() {
  const { design, preference, setTheme } = useTheme();
  const group = useId();
  const [error, setError] = useState('');
  const { sessionDensity, setSessionDensity } = useWorkspaceLayout();
  return <div className="space-y-4">
    <h2>Appearance</h2>
    <p className="text-sm text-on-surface-variant">Your theme is saved in this browser and also appears on the sign-in screen.</p>
    <fieldset className="min-w-0">
      <legend className="mb-2 text-sm font-semibold">Workspace theme</legend>
      <div className="design-gallery">
        {designs.map(({ id, name, image }) => (
          <label key={id} className="design-option">
            <input type="radio" className="sr-only" name={group} value={id} checked={design === id}
              onChange={() => {
                try { setDesign(id); setError(''); }
                catch { setError('Could not save your theme. Check whether browser storage is enabled.'); }
              }} />
            {image ? <img src={image} alt="" /> : <div className="basic-preview" aria-hidden>&gt;_</div>}
            {design === id && <Check size={22} aria-hidden />}
            <span>{name}</span>
          </label>
        ))}
      </div>
    </fieldset>
    <div className="grid gap-4 [grid-template-columns:repeat(auto-fit,minmax(min(100%,13rem),1fr))]">
      <label className="grid gap-2 text-sm">Display mode
        <select className="bg-surface-container-high border border-outline-variant text-on-surface p-3" value={preference} onChange={event => {
          try { setTheme(event.target.value as ThemePreference); setError(''); }
          catch { setError('Could not save your theme. Check whether browser storage is enabled.'); }
        }}>
          <option value="system">Follow device</option><option value="dark">Dark</option><option value="light">Light</option>
        </select>
      </label>
      <label className="grid gap-2 text-sm">Session list density
        <select className="bg-surface-container-high border border-outline-variant text-on-surface p-3" value={sessionDensity}
          onChange={event => {
            try { setSessionDensity(event.target.value === 'compact' ? 'compact' : 'comfortable'); setError(''); }
            catch { setError('Could not save your session list density. Check whether browser storage is enabled.'); }
          }}>
          <option value="comfortable">Comfortable</option><option value="compact">Compact</option>
        </select>
      </label>
    </div>
    <DesktopPresenceControls />
    {error && <p role="alert" className="text-error text-sm">{error}</p>}
  </div>;
}
