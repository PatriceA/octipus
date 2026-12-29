'use client';

/** Desktop: the desk pet's switch, the same one as in the tray menu. */
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useEffect, useState } from 'react';
import { type DeskPetStatus, onDeskPetSwitched, readDeskPetStatus, setDeskPet } from '@/lib/tauri-desk-pet';

const KEY = ['desk-pet'];

/** What this computer cannot do, so the setting promises no more. */
function limits(status: DeskPetStatus): string {
  return [
    !status.placed && 'Under Wayland your desktop decides where the window goes: it may not stay on top, sleep in a corner or remember its place.',
    !status.seesFullscreen && 'It cannot tell that another app is full-screen here, apart from X11 apps such as many games.',
  ].filter(Boolean).join(' ');
}

export function DeskPetSetting({ name }: { name: string }) {
  const queries = useQueryClient();
  const [error, setError] = useState<string | null>(null);
  const { data: status } = useQuery({ queryKey: KEY, queryFn: readDeskPetStatus });

  useEffect(() => {
    let stop: (() => void) | undefined;
    let gone = false;
    void onDeskPetSwitched(() => void queries.invalidateQueries({ queryKey: KEY }))
      .then(unlisten => { if (gone) unlisten(); else stop = unlisten; })
      .catch(err => console.warn('the tray’s desk pet switch is not heard', err));
    return () => { gone = true; stop?.(); };
  }, [queries]);

  async function toggle(on: boolean) {
    setError(null);
    try {
      await setDeskPet(on);
    } catch (err) {
      console.warn('the desk pet could not be switched', err);
      setError(`Could not change the desk pet: ${err instanceof Error ? err.message : String(err)}`);
    }
    await queries.invalidateQueries({ queryKey: KEY });
  }

  return (
    <div>
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={status?.on ?? false} disabled={!status} onChange={e => void toggle(e.target.checked)} />
        Desk pet: keep {name} on screen, on top of other windows
      </label>
      <p className="ml-6 mt-1 text-xs text-on-surface-variant">
        A badge shows what waits for you; click to open it, drag to move. It hides while an app is full-screen.
        {status && ` ${limits(status)}`}
      </p>
      {error && <p role="alert" className="ml-6 mt-1 text-xs text-error">{error}</p>}
    </div>
  );
}
