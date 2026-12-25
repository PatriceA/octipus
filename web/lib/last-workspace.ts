/**
 * The workspace selected last in this browser, to name it at the next load when
 * the user lost access meanwhile. It belongs to one account: another one
 * signing in here never sees the name.
 */
const KEY = 'octipus.activeSpace';

export function rememberWorkspace(userId: string, workspace: { id: string; name: string }): void {
  localStorage.setItem(KEY, JSON.stringify({ userId, id: workspace.id, name: workspace.name }));
}

export function lastWorkspace(userId: string): { id: string; name: string } | null {
  try {
    const raw = localStorage.getItem(KEY);
    const last = raw ? (JSON.parse(raw) as { userId?: string; id: string; name: string }) : null;
    return last?.userId === userId ? last : null;
  } catch (err) {
    console.warn('Unreadable remembered workspace', err);
    return null;
  }
}

export const forgetWorkspace = () => localStorage.removeItem(KEY);
