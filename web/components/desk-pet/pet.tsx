'use client';

/**
 * The desk pet's window (`web/src-tauri/src/desk_pet.rs`): the companion's
 * avatar and a badge. It has no sign-in and no connection of its own; it draws
 * what it is told. A click leads to what waits, a drag moves it.
 */
import { useEffect, useRef, useState } from 'react';
import { deskPetBadge, deskPetLabel, isDrag } from '../../../src/shared/desk-pet';
import { CompanionAvatar } from '@/components/companion/companion-avatar';
import { type DeskPetView, dragDeskPet, onDeskPetView, openFromDeskPet, readDeskPetView } from '@/lib/tauri-desk-pet';
import './pet.css';

const warn = (what: string) => (err: unknown) => console.warn(what, err);

export function DeskPet() {
  const [view, setView] = useState<DeskPetView | null>(null);
  /** Where the button went down; unset once the press became a drag. */
  const press = useRef<{ x: number; y: number } | null>(null);

  useEffect(() => {
    let stop: (() => void) | undefined;
    let gone = false;
    let heard = false;
    // Listen first, then ask: a change between the two is not lost, and the
    // older answer does not undo it.
    void onDeskPetView(next => { heard = true; setView(next); })
      .then(async unlisten => {
        if (gone) return unlisten();
        stop = unlisten;
        const now = await readDeskPetView();
        if (!gone && !heard) setView(now);
      })
      .catch(warn('the desk pet cannot hear how to look'));
    return () => { gone = true; stop?.(); };
  }, []);

  // Mouse events, not pointer events: the system takes the button's release
  // with it when it moves the window, so WebKitGTK sends no `pointerdown` for
  // the next press. On the window, for a flick that leaves the pet.
  useEffect(() => {
    const move = (event: MouseEvent) => {
      if (!press.current || !(event.buttons & 1) || !isDrag(press.current, { x: event.screenX, y: event.screenY })) return;
      press.current = null;
      void dragDeskPet().catch(warn('the desk pet cannot be moved'));
    };
    window.addEventListener('mousemove', move);
    return () => window.removeEventListener('mousemove', move);
  }, []);

  if (!view) return null;
  const badge = deskPetBadge(view.waiting);
  const label = deskPetLabel(view.waiting);

  return (
    <button type="button" className="desk-pet" data-solid={view.solid ? '' : undefined} data-asleep={view.asleep ? '' : undefined}
      aria-label={label} title={label}
      onContextMenu={event => event.preventDefault()}
      onMouseDown={event => { if (event.button === 0) press.current = { x: event.screenX, y: event.screenY }; }}
      // A keyboard has no press to tell from a drag; the window takes none anyway.
      onClick={event => {
        if (event.detail !== 0 && !press.current) return;
        press.current = null;
        void openFromDeskPet().catch(warn('the desk pet cannot open the app'));
      }}>
      <CompanionAvatar own character={view.character} appearance={view.appearance ?? undefined}
        state={view.state} animated={view.motion} size={80} />
      {view.asleep && <span className="desk-pet-zzz" aria-hidden="true">z</span>}
      {badge && <span className="desk-pet-badge" aria-hidden="true">{badge}</span>}
    </button>
  );
}
