export const OPEN_SESSIONS_LAUNCHER = 'octipus:open-sessions-launcher';

export function openSessionsLauncher() {
  window.dispatchEvent(new Event(OPEN_SESSIONS_LAUNCHER));
}
