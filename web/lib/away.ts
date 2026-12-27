'use client';

/**
 * Desktop: whether the user is away from the computer (screen locked, or no
 * input for a while — `web/src-tauri/src/away.rs`), and the notifications held
 * meanwhile. In a browser nobody is ever away here.
 */
import { useCallback, useEffect, useRef } from 'react';
import type { PresenceMoment, PresenceMomentKind } from '../../src/shared/companion-presence';
import { getCompanionPrefs } from './companion-prefs';
import { isDesktop } from './tauri-backend';
import { type DevicePresence, onDevicePresence, readDevicePresence } from './tauri-companion';

export interface Held {
  moment: PresenceMoment;
  /** The request a question or approval waits on, to tell whether it still does. */
  requestId?: string;
}

let deviceAway = false;
const listeners = new Set<() => void>();

/**
 * Away, with holding switched on: nothing on the screen counts as seen, and
 * notifications wait.
 */
export function isLeft(): boolean {
  return deviceAway && getCompanionPrefs().holdWhileAway;
}

/** Called when the user leaves or returns. Returns the way to stop. */
export function onAwayChange(listener: () => void): () => void {
  listeners.add(listener);
  return () => { listeners.delete(listener); };
}

function setDeviceAway(away: boolean): void {
  if (away === deviceAway) return;
  deviceAway = away;
  for (const listener of listeners) listener();
}

const SAID: Array<[PresenceMomentKind, (count: number) => string]> = [
  ['needs_input', count => `${count} ${count === 1 ? 'needs' : 'need'} your input`],
  ['failed', count => `${count} hit a problem`],
  ['done', count => `${count} finished`],
];

/** One line for several held notifications, the most pressing kind first. */
export function summary(moments: PresenceMoment[]): { body: string; kind: PresenceMomentKind } {
  const counts = SAID.map(([kind, say]) => ({ kind, say, count: moments.filter(moment => moment.kind === kind).length }))
    .filter(entry => entry.count > 0);
  return { body: `${counts.map(entry => entry.say(entry.count)).join(', ')}.`, kind: counts[0]?.kind ?? 'done' };
}

/** Keeps notifications for the next return; `since` when their absence began earlier. */
export type Hold = (items: Held[], since?: number) => void;

/**
 * Watches for the user leaving and returning. Returns `hold`, for what arrives
 * while `isLeft()`; `onBack` gets that on return, with when the absence began.
 * Mounted once.
 */
export function useAwayHold(onBack: (held: Held[], awaySince: number, hold: Hold) => void): Hold {
  const awaySince = useRef<number | null>(null);
  const held = useRef<Held[]>([]);
  const back = useRef(onBack);
  useEffect(() => { back.current = onBack; }, [onBack]);
  const hold = useCallback<Hold>((items, since) => {
    held.current.push(...items);
    if (since != null && awaySince.current != null) awaySince.current = Math.min(awaySince.current, since);
  }, []);

  useEffect(() => {
    if (!isDesktop()) return;
    let stop: (() => void) | undefined;
    let gone = false;
    let heard = false;
    const apply = (presence: DevicePresence) => {
      if (presence.away) {
        awaySince.current ??= Date.now() - presence.idleSeconds * 1000;
        setDeviceAway(true);
        return;
      }
      const since = awaySince.current;
      awaySince.current = null;
      const items = held.current;
      held.current = [];
      setDeviceAway(false);
      if (since != null) back.current(items, since, hold);
    };
    // Listen first, then ask: a change between the two is not lost, and the
    // older answer does not undo it.
    void onDevicePresence(presence => { heard = true; apply(presence); })
      .then(async unlisten => {
        if (gone) return unlisten();
        stop = unlisten;
        const now = await readDevicePresence();
        if (!gone && !heard) apply(now);
      })
      .catch(err => console.warn('cannot tell whether you are away; notifications are not held', err));
    return () => {
      gone = true;
      stop?.();
      awaySince.current = null;
      setDeviceAway(false);
    };
  }, [hold]);

  return hold;
}
