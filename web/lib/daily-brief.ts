'use client';

import { useEffect, useSyncExternalStore } from 'react';
import { localToday } from '@/components/todos/model';

/**
 * When the daily brief is due: the first use of the app on a day, or after
 * three hours without any input. Per device (localStorage): being away from
 * the laptop says nothing about the phone.
 */
export interface BriefState {
  /** The last input seen. */
  activeAt: number;
  /** The local day of that input. */
  day: string;
  /** The last input before the absence that opened the brief. */
  since: number | null;
  open: boolean;
}

const KEY = 'octipus.brief';
export const AWAY_MS = 3 * 60 * 60_000;
/** Input is noted at most this often: `pointermove` fires continuously. */
const NOTE_EVERY_MS = 30_000;

const listeners = new Set<() => void>();
let cached: { raw: string | null; state: BriefState | null } = { raw: null, state: null };

function read(): BriefState | null {
  let raw: string | null = null;
  try {
    raw = localStorage.getItem(KEY);
  } catch {
    return cached.state;
  }
  if (raw === cached.raw) return cached.state;
  let state: BriefState | null = null;
  try {
    const v = JSON.parse(raw ?? 'null') as Partial<BriefState> | null;
    if (v && typeof v.activeAt === 'number' && typeof v.day === 'string') {
      state = { activeAt: v.activeAt, day: v.day, since: typeof v.since === 'number' ? v.since : null, open: v.open === true };
    }
  } catch {
    state = null;
  }
  cached = { raw, state };
  return state;
}

function write(state: BriefState): void {
  const raw = JSON.stringify(state);
  cached = { raw, state };
  try {
    localStorage.setItem(KEY, raw);
  } catch {
    // Private mode: the brief is kept for this tab only.
  }
  for (const listener of listeners) listener();
}

/** The state after input at `now`. */
export function noteActivity(previous: BriefState | null, now: number): BriefState {
  const day = localToday(new Date(now));
  if (previous && previous.day === day && now - previous.activeAt < AWAY_MS) return { ...previous, activeAt: now };
  return { activeAt: now, day, since: previous?.activeAt ?? null, open: true };
}

/** The brief after an absence the desktop app saw, from its start; one already open keeps its older start. */
export function openBrief(since: number): void {
  const state = read();
  const now = Date.now();
  write({
    activeAt: state?.activeAt ?? now,
    day: state?.day ?? localToday(new Date(now)),
    since: state?.open && state.since != null ? Math.min(state.since, since) : since,
    open: true,
  });
}

export function dismissBrief(): void {
  const state = read();
  if (state) write({ ...state, open: false });
}

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  window.addEventListener('storage', listener);
  return () => {
    listeners.delete(listener);
    window.removeEventListener('storage', listener);
  };
}

export function useBrief(): BriefState | null {
  return useSyncExternalStore(subscribe, read, () => null);
}

/** Watch for input anywhere in the app. Mounted once, around every page. */
export function useBriefClock(): void {
  useEffect(() => {
    let noted = 0;
    const note = () => {
      const now = Date.now();
      if (document.visibilityState !== 'visible' || now - noted < NOTE_EVERY_MS) return;
      noted = now;
      write(noteActivity(read(), now));
    };
    const events = ['pointerdown', 'pointermove', 'keydown', 'focus'] as const;
    for (const event of events) window.addEventListener(event, note, true);
    document.addEventListener('visibilitychange', note);
    note();
    return () => {
      for (const event of events) window.removeEventListener(event, note, true);
      document.removeEventListener('visibilitychange', note);
    };
  }, []);
}

/** Agents' work in a window, as `/digest/away` counts it. Absent when there is none. */
export interface SavedTime { minutes: number; mail: number; drafts: number; documents: number }

export function savedText(saved: SavedTime): string {
  const { minutes } = saved;
  const time = minutes < 60 ? `${minutes} min` : `${Math.round(minutes / 6) / 10} h`;
  const count = (n: number, one: string) => (n > 0 ? `${n} ${one}${n === 1 ? '' : 's'}` : '');
  const what = [
    saved.mail > 0 ? `${saved.mail} mail${saved.mail === 1 ? '' : 's'} sorted` : '',
    count(saved.drafts, 'draft'),
    count(saved.documents, 'document'),
  ].filter(Boolean).join(', ');
  return `About ${time} saved (estimate): ${what}`;
}
