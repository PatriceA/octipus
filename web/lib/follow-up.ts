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

/**
 * Matches the root's receipts (`chat.steering`) to this tab's steered
 * messages, oldest first. A CLI names the batch it took (`submitted` with
 * `id` and `count`) and later says it read that batch (`read` with `id`);
 * the built-in loop says how many it read (`read` with `count`). A receipt
 * can arrive before the delivery answer it belongs to: it waits for it.
 */
export class SteerReceipts {
  private unassigned: string[] = [];
  private batches = new Map<string, string[]>();
  /** Batches named before their messages were known: id → how many are missing. */
  private early: Array<{ id: string; missing: number; read: boolean }> = [];
  /** Reads by count before their messages were known. */
  private earlyReads = 0;

  /** A steered message (its `turnId`). Returns it if it is already read. */
  steered(turnId: string): string[] {
    if (this.earlyReads > 0) {
      this.earlyReads--;
      return [turnId];
    }
    const pending = this.early[0];
    if (pending) {
      const batch = this.batches.get(pending.id) ?? [];
      batch.push(turnId);
      this.batches.set(pending.id, batch);
      if (--pending.missing === 0) {
        this.early.shift();
        if (pending.read) {
          this.batches.delete(pending.id);
          return batch;
        }
      }
      return [];
    }
    this.unassigned.push(turnId);
    return [];
  }

  /** `submitted`: the next `count` steers are batch `id`. */
  submitted(id: string, count: number): void {
    const taken = this.unassigned.splice(0, count);
    this.batches.set(id, taken);
    if (taken.length < count) this.early.push({ id, missing: count - taken.length, read: false });
  }

  /** `read`: the messages now read (their `turnId`s). */
  read(receipt: { id?: string; count?: number }): string[] {
    if (receipt.id !== undefined) {
      const early = this.early.find((entry) => entry.id === receipt.id);
      if (early) {
        early.read = true;
        const known = this.batches.get(receipt.id) ?? [];
        this.batches.set(receipt.id, []);
        return known;
      }
      const batch = this.batches.get(receipt.id);
      this.batches.delete(receipt.id);
      // A batch this tab never saw submitted (a CLI without `submitted`): the oldest one.
      return batch ?? this.unassigned.splice(0, 1);
    }
    const count = receipt.count ?? 1;
    const taken = this.unassigned.splice(0, count);
    this.earlyReads += count - taken.length;
    return taken;
  }

  /** Every message still waiting to be read; the tracker is empty after. */
  drain(): string[] {
    const out = [...this.unassigned, ...[...this.batches.values()].flat()];
    this.unassigned = [];
    this.batches.clear();
    this.early = [];
    this.earlyReads = 0;
    return out;
  }
}

/** A long press on touch: the time before it counts. */
export const LONG_PRESS_MS = 500;
/** Holding the modifier this long shows what Mod+Enter would do. */
export const MODIFIER_PREVIEW_MS = 150;
