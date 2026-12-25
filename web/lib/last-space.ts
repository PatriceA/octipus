/**
 * The space selected last in this browser, to name it at the next load when
 * the user lost access meanwhile. It belongs to one account: another one
 * signing in here never sees the name.
 */
const KEY = 'octipus.activeSpace';

export function rememberSpace(userId: string, space: { id: string; name: string }): void {
  localStorage.setItem(KEY, JSON.stringify({ userId, id: space.id, name: space.name }));
}

export function lastSpace(userId: string): { id: string; name: string } | null {
  try {
    const raw = localStorage.getItem(KEY);
    const space = raw ? (JSON.parse(raw) as { userId?: string; id: string; name: string }) : null;
    return space?.userId === userId ? space : null;
  } catch (err) {
    console.warn('Unreadable remembered space', err);
    return null;
  }
}

export const forgetSpace = () => localStorage.removeItem(KEY);
