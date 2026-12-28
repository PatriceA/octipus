/**
 * Follow-ups while a turn runs (steering v2, S7): which key does what, the
 * default (steer or queue) per device and per conversation, and the read
 * receipts of steered messages. The copy never calls a steer an interrupt:
 * a steer joins the running turn; nothing is stopped.
 */

/** What Enter does while a turn runs. */
export type FollowUpMode = 'steer' | 'queue';

/** What a key press in the composer asks for. */
export type ComposerAction = 'send' | FollowUpMode | 'steer-first-queued';

export const FOLLOW_UP_LABEL: Record<FollowUpMode, string> = {
  steer: 'Steer',
  queue: 'Queue',
};

export const FOLLOW_UP_DESCRIPTION: Record<FollowUpMode, string> = {
  steer: 'The agent reads it during this turn',
  queue: 'Runs as its own turn after this one',
};

export const otherMode = (mode: FollowUpMode): FollowUpMode => (mode === 'steer' ? 'queue' : 'steer');

/** Mac uses ⌘, elsewhere Ctrl. */
export const isMac = (): boolean => typeof navigator !== 'undefined' && /Mac|iPhone|iPad/.test(navigator.platform || navigator.userAgent);
export const modKeyLabel = (): string => (isMac() ? '⌘' : 'Ctrl');

/**
 * Enter sends with the default; Mod+Enter does the other one while a turn
 * runs; Mod+Shift+Enter steers the first queued message. With no turn
 * running every Enter just sends. `null`: not a send key.
 */
export function composerAction(key: { key: string; shiftKey: boolean; metaKey: boolean; ctrlKey: boolean }, running: boolean, defaultMode: FollowUpMode): ComposerAction | null {
  if (key.key !== 'Enter') return null;
  const mod = key.metaKey || key.ctrlKey;
  if (key.shiftKey && !mod) return null; // a new line
  if (!running) return 'send';
  if (mod && key.shiftKey) return 'steer-first-queued';
  return mod ? otherMode(defaultMode) : defaultMode;
}

/**
 * The `chat.send` mode of a follow-up. A steer asks for `auto`: it joins the
 * turn when the turn takes guidance and queues (saying why) when it cannot,
 * so nothing is lost.
 */
export const sendModeOf = (mode: FollowUpMode | undefined): 'auto' | 'queue' | undefined => (mode === 'queue' ? 'queue' : mode === 'steer' ? 'auto' : undefined);

const DEVICE_KEY = 'octipus.followUp.default';
const sessionKey = (sessionId: string) => `octipus.followUp.session.${sessionId}`;

const read = (key: string): FollowUpMode | null => {
  try {
    const value = localStorage.getItem(key);
    return value === 'steer' || value === 'queue' ? value : null;
  } catch {
    return null;
  }
};
const write = (key: string, value: FollowUpMode | null) => {
  try {
    if (value) localStorage.setItem(key, value);
    else localStorage.removeItem(key);
  } catch {
    // Private mode: the choice lasts this page only.
  }
};

export interface FollowUpDefault {
  /** What Enter does in this conversation. */
  mode: FollowUpMode;
  device: FollowUpMode;
  /** This conversation's own choice; null = it follows the device. */
  session: FollowUpMode | null;
}

export function readFollowUpDefault(sessionId: string | null): FollowUpDefault {
  const device = read(DEVICE_KEY) ?? 'steer';
  const session = sessionId ? read(sessionKey(sessionId)) : null;
  return { mode: session ?? device, device, session };
}

/** `scope` `device`: every conversation without its own choice; `session`: this one only (null clears it). */
export function writeFollowUpDefault(scope: 'device' | 'session', sessionId: string | null, mode: FollowUpMode | null): void {
  if (scope === 'device') write(DEVICE_KEY, mode ?? 'steer');
  else if (sessionId) write(sessionKey(sessionId), mode);
}

/** How a message sent into a running turn stands. */
export type SteerState = 'waiting' | 'read' | 'unconfirmed';

export const STEER_BADGE: Record<SteerState, string> = {
  waiting: 'Steer · waiting to be read',
  read: 'Sent mid-turn',
  unconfirmed: 'Delivery not confirmed',
};

export { SteerReceipts } from '../../src/shared/steer-receipts';

/**
 * Stop & send for a steer (S4 step 4): offered once this tab's steer has
 * waited this long unread. Never done on its own: stopping by itself could
 * run a message twice.
 */
export const STOP_AND_SEND_AFTER_MS = 60_000;

/** A long press on touch: the time before it counts. */
export const LONG_PRESS_MS = 500;
/** Holding the modifier this long shows what Mod+Enter would do. */
export const MODIFIER_PREVIEW_MS = 150;
