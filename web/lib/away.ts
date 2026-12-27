'use client';

/**
 * Desktop: notifications held while the user is away from the computer (screen
 * locked, or no input for a while — `web/src-tauri/src/away.rs`), and handed
 * over when they are back. In a browser nothing is ever held.
 */
import { useCallback, useEffect, useRef } from 'react';
import type { PresenceMoment, PresenceMomentKind } from '../../src/shared/companion-presence';
import { isDesktop } from './tauri-backend';
import { type DevicePresence, onDevicePresence, readDevicePresence } from './tauri-companion';

export interface Held {
  moment: PresenceMoment;
  /** The request a question or approval waits on, to tell whether it still does. */
  requestId?: string;
}

/** The oldest go first: a night's work must not grow without end. */
const HELD = 50;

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

/**
 * Returns `hold`: while the user is away it takes the notification and answers
 * true. `onBack` gets what was taken, and when the absence began.
 */
export function useAwayHold(onBack: (held: Held[], awaySince: number) => void): (item: Held) => boolean {
  const awaySince = useRef<number | null>(null);
  const held = useRef<Held[]>([]);
  const back = useRef(onBack);
  useEffect(() => { back.current = onBack; }, [onBack]);

  useEffect(() => {
    if (!isDesktop()) return;
    let stop: (() => void) | undefined;
    let gone = false;
    let heard = false;
    const apply = (presence: DevicePresence) => {
      if (presence.away) {
        awaySince.current ??= Date.now() - presence.idleSeconds * 1000;
        return;
      }
      const since = awaySince.current;
      awaySince.current = null;
      const items = held.current;
      held.current = [];
      if (since != null) back.current(items, since);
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
    return () => { gone = true; stop?.(); };
  }, []);

  return useCallback((item: Held) => {
    if (awaySince.current == null) return false;
    held.current = [...held.current, item].slice(-HELD);
    return true;
  }, []);
}
