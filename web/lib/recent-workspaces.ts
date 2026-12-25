import { create } from 'zustand';
import { persist } from 'zustand/middleware';

const KEPT = 50;

interface RecentWorkspaces {
  /** Per user, the workspaces of this browser with the last used first. */
  users: Record<string, string[]>;
  remember: (user: string, workspace: string) => void;
}

export const useRecentWorkspaces = create<RecentWorkspaces>()(
  persist(
    set => ({
      users: {},
      remember: (user, workspace) => set(state => {
        const previous = state.users[user] ?? [];
        if (previous[0] === workspace) return state;
        return { users: { ...state.users, [user]: [workspace, ...previous.filter(id => id !== workspace)].slice(0, KEPT) } };
      }),
    }),
    { name: 'octipus-recent-workspaces' },
  ),
);

/** `items` with the last used first; never used ones keep their order behind them. */
export function byRecentUse<T extends { id: string }>(items: T[], recent: string[] = []): T[] {
  const place = (id: string) => { const at = recent.indexOf(id); return at < 0 ? recent.length : at; };
  return [...items].sort((a, b) => place(a.id) - place(b.id));
}
