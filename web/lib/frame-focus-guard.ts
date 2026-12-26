'use client';

import { type RefObject, useEffect } from 'react';

/**
 * Focus guard (inline-ui spec S14) for a frame running code that is not ours:
 * focus that lands in the frame while the user is typing on this page (a key
 * other than Tab within the last second), or with no user activation at all
 * (a click inside a frame activates this page; a script's focus() does not),
 * was taken by the frame's script — give it back and stop the frame.
 */
export function useFrameFocusGuard(active: boolean, frameRef: RefObject<HTMLIFrameElement | null>, onTaken: () => void, mountKey: unknown = 0) {
  useEffect(() => {
    if (!active) return;
    const frame = frameRef.current;
    if (!frame) return;
    const activation = (navigator as Navigator & { userActivation?: { isActive: boolean } }).userActivation;
    let lastTab = 0;
    let lastKey = 0;
    let previous: Element | null = document.activeElement;
    const onKey = (e: KeyboardEvent) => { if (e.key === 'Tab') lastTab = Date.now(); else lastKey = Date.now(); };
    const onFocusIn = () => { previous = document.activeElement; };
    const onBlur = () => {
      setTimeout(() => {
        if (document.activeElement !== frame) return;
        const now = Date.now();
        if (now - lastTab < 1000) return;
        const typing = now - lastKey < 1000;
        if (!typing && (!activation || activation.isActive)) return;
        if (previous instanceof HTMLElement) previous.focus();
        onTaken();
      }, 0);
    };
    window.addEventListener('keydown', onKey, true);
    document.addEventListener('focusin', onFocusIn);
    window.addEventListener('blur', onBlur);
    return () => {
      window.removeEventListener('keydown', onKey, true);
      document.removeEventListener('focusin', onFocusIn);
      window.removeEventListener('blur', onBlur);
    };
    // `onTaken` only sets state; a new function each render must not restart the guard.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [active, mountKey]);
}
