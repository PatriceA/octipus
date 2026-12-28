/**
 * The desktop app's quick-ask panel (`web/src-tauri/src/quick_ask.rs`): the
 * shortcut's press and release, and the panel window. Desktop only; the Tauri
 * API is imported on demand.
 */

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<T>(command, args);
}

/** Whether the shortcut is still down: the panel may load after the press. */
export const quickAskHeld = () => call<boolean>('quick_ask_held');
export const hideQuickAsk = () => call<void>('quick_ask_hide');
/** Show the hidden panel again, without taking the keyboard. */
export const showQuickAsk = () => call<void>('quick_ask_show');
/** Give the panel the keyboard; it opens without it. */
export const focusQuickAsk = () => call<void>('quick_ask_focus');
/** Show the main window on `session`; on the companion page without one. */
export const openFromQuickAsk = (session: string | null) => call<void>('quick_ask_open', { session });

/** Resolves once both are heard, with the way to stop. */
export async function onShortcut(pressed: () => void, released: () => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  const stops = await Promise.all([listen('quick-ask:press', pressed), listen('quick-ask:release', released)]);
  return () => stops.forEach(stop => stop());
}

/** For the main window: a conversation the panel asked to open. */
export async function onQuickAskOpen(open: (session: string | null) => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  return listen<string | null>('quick-ask:open', event => open(event.payload));
}
