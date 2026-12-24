'use client';

import { type RefObject, useEffect, useState } from 'react';
import type { CompanionState } from '../../../src/shared/companion';

/** One-shot movement when the presence changes to a moment worth noticing. */
export type CompanionBeat = 'celebrate' | 'alert' | 'curious';
const BEATS: Partial<Record<CompanionState, CompanionBeat>> = { done: 'celebrate', interrupted: 'alert', waiting: 'curious' };
const BEAT_MS = 1400;

/** Mean rest between blinks. The other states move already, or sleep. */
export const BLINK_EVERY_MS: Partial<Record<CompanionState, number>> = { idle: 11_000, done: 8_000 };
/** A whole `idle.webp` loop, which holds one blink wherever it starts. */
const BLINK_MS = 2700;

export function useBeat(state: CompanionState): CompanionBeat | undefined {
  const [seen, setSeen] = useState({ state, beat: undefined as CompanionBeat | undefined });
  if (seen.state !== state) setSeen({ state, beat: BEATS[state] });
  useEffect(() => {
    if (!seen.beat) return;
    const timer = setTimeout(() => setSeen(now => ({ ...now, beat: undefined })), BEAT_MS);
    return () => clearTimeout(timer);
  }, [seen]);
  return seen.beat;
}

/** True while a blink plays. Nothing runs between blinks but one timer. */
export function useBlink(every: number | undefined): boolean {
  const [blinking, setBlinking] = useState(false);
  useEffect(() => {
    if (!every) return;
    let timer: ReturnType<typeof setTimeout>;
    const rest = () => {
      setBlinking(false);
      // Uneven, so that two avatars do not blink together.
      timer = setTimeout(blink, every * (0.7 + Math.random() * 0.6));
    };
    const blink = () => {
      setBlinking(true);
      timer = setTimeout(rest, BLINK_MS);
    };
    rest();
    return () => { clearTimeout(timer); setBlinking(false); };
  }, [every]);
  return blinking;
}

export function useOnScreen(ref: RefObject<Element | null>, watch: boolean): boolean {
  const [onScreen, setOnScreen] = useState(true);
  useEffect(() => {
    const element = ref.current;
    if (!watch || !element) return;
    const observer = new IntersectionObserver(entries => setOnScreen(entries.at(-1)?.isIntersecting ?? true));
    observer.observe(element);
    return () => observer.disconnect();
  }, [ref, watch]);
  return onScreen;
}

/** Lean toward the pointer: the artwork's eyes are part of the picture. */
export function useLean(ref: RefObject<HTMLElement | null>, follow: boolean): void {
  useEffect(() => {
    const element = ref.current;
    if (!follow || !element) return;
    const lean = (event: PointerEvent) => {
      const box = element.getBoundingClientRect();
      const toward = (event.clientX - box.left - box.width / 2) / (window.innerWidth / 2);
      element.style.setProperty('--companion-lean', `${(Math.max(-1, Math.min(1, toward)) * 8).toFixed(1)}deg`);
    };
    window.addEventListener('pointermove', lean, { passive: true });
    return () => {
      window.removeEventListener('pointermove', lean);
      element.style.removeProperty('--companion-lean');
    };
  }, [ref, follow]);
}
