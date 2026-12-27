/**
 * The desktop app's companion surfaces (`web/src-tauri/src/companion.rs`):
 * the animated tray icon with its status line and waiting requests, and
 * native notifications; and whether the user is away (`away.rs`).
 * Desktop only; the Tauri API is imported on demand so it never lands in the
 * web bundle's hot path.
 */

export interface TrayUpdate {
  /** PNG frames of the icon animation. */
  frames: number[][];
  intervalMs: number;
  loop: boolean;
  /** Hover text and the first line of the tray menu. */
  status: string;
}

export async function updateTray(update: TrayUpdate): Promise<void> {
  const { invoke } = await import('@tauri-apps/api/core');
  await invoke('companion_update', {
    frames: update.frames,
    intervalMs: update.intervalMs,
    looping: update.loop,
    status: update.status,
  });
}

/** A native notification. Muting from the tray menu is enforced on the Rust side. */
export async function notifyDesktop(title: string, body: string): Promise<void> {
  const { invoke } = await import('@tauri-apps/api/core');
  await invoke('companion_notify', { title, body });
}

/** What the tray menu lists as waiting; `total` counts those not listed too. */
export async function updateTrayRequests(requests: import('./pending-requests').Waiting[], total: number): Promise<void> {
  const { invoke } = await import('@tauri-apps/api/core');
  await invoke('companion_requests', { requests, total });
}

/** `approve`, `deny` or `open`, picked in the tray menu. Resolves with the way to stop. */
export async function onTrayAnswer(answer: (id: string, action: string) => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  return listen<{ id: string; action: string }>('tray:answer', (event) => answer(event.payload.id, event.payload.action));
}

/** What the computer says about its user (`web/src-tauri/src/away.rs`). */
export interface DevicePresence {
  /** Screen locked, or no input for a while. */
  away: boolean;
  /** How long there had been no input, while away. */
  idleSeconds: number;
  seesIdle: boolean;
  seesLock: boolean;
}

export async function readDevicePresence(): Promise<DevicePresence> {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<DevicePresence>('companion_away');
}

/** Called on each change. Resolves with the way to stop. */
export async function onDevicePresence(changed: (presence: DevicePresence) => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  return listen<DevicePresence>('companion:away', (event) => changed(event.payload));
}
