import { useEffect } from 'react';
import { isLeft, onAwayChange } from './away';

/** What was already notified, shared by the user's tabs so only one of them speaks up: event ids, and turn ids a page answers for itself. */
const NOTIFIED_KEY = 'octipus.companion.notified';

function read(): string[] {
  return JSON.parse(localStorage.getItem(NOTIFIED_KEY) ?? '[]') as string[];
}

/** First to claim an event or turn has it; everyone else stays quiet. */
export function claim(id: string): boolean {
  try {
    const seen = read();
    if (seen.includes(id)) return false;
    localStorage.setItem(NOTIFIED_KEY, JSON.stringify([...seen, id].slice(-100)));
  } catch (err) {
    console.warn('notification de-duplication unavailable; this tab notifies anyway', err);
  }
  return true;
}

function release(id: string): void {
  try {
    localStorage.setItem(NOTIFIED_KEY, JSON.stringify(read().filter(seen => seen !== id)));
  } catch (err) {
    console.warn('could not give a turn back to the notifications', err);
  }
}

/**
 * This page shows the answer of the turn `turnId` itself, so no tab or window
 * notifies of it as well. Only while the user can see it: with `focused`, the
 * window must also have the focus. A page that is left, whose window goes to
 * the back, or whose computer is left, leaves the answer to the notification.
 */
export function useAnswerShownHere(turnId: string | null, { focused }: { focused: boolean }) {
  useEffect(() => {
    if (!turnId) return;
    let mine = false;
    const leave = () => {
      if (mine) release(turnId);
      mine = false;
    };
    const look = () => {
      const seen = !isLeft() && document.visibilityState === 'visible' && (!focused || document.hasFocus());
      if (seen === mine) return;
      if (seen) mine = claim(turnId);
      else leave();
    };
    look();
    const stopWatching = onAwayChange(look);
    window.addEventListener('focus', look);
    window.addEventListener('blur', look);
    window.addEventListener('pagehide', leave);
    document.addEventListener('visibilitychange', look);
    return () => {
      stopWatching();
      window.removeEventListener('focus', look);
      window.removeEventListener('blur', look);
      window.removeEventListener('pagehide', leave);
      document.removeEventListener('visibilitychange', look);
      leave();
    };
  }, [turnId, focused]);
}
