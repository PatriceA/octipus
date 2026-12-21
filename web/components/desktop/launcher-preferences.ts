import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export const MAX_LAUNCHER_PINS = 6;

interface RecentDestination {
  id: string;
  href: string;
}

interface LauncherPreferences {
  pins: string[];
  recent: RecentDestination[];
  showRecent: boolean;
}

export const defaultLauncherPreferences: LauncherPreferences = {
  pins: ['today', 'sessions', 'todos'],
  recent: [],
  showRecent: true,
};

interface LauncherPreferenceStore {
  workspaces: Record<string, LauncherPreferences>;
  togglePin: (workspace: string, id: string) => void;
  rememberDestination: (workspace: string, destination: RecentDestination) => void;
  toggleRecent: (workspace: string) => void;
}

export const useLauncherPreferences = create<LauncherPreferenceStore>()(
  persist(
    set => ({
      workspaces: {},
      togglePin: (workspace, id) => set(state => {
        const previous = state.workspaces[workspace] ?? defaultLauncherPreferences;
        const pins = previous.pins.includes(id)
          ? previous.pins.filter(item => item !== id)
          : previous.pins.length < MAX_LAUNCHER_PINS ? [...previous.pins, id] : previous.pins;
        return pins === previous.pins ? state : {
          workspaces: { ...state.workspaces, [workspace]: { ...previous, pins } },
        };
      }),
      rememberDestination: (workspace, destination) => set(state => {
        const previous = state.workspaces[workspace] ?? defaultLauncherPreferences;
        if (previous.recent[0]?.id === destination.id && previous.recent[0].href === destination.href) return state;
        const recent = [destination, ...previous.recent.filter(item => item.id !== destination.id)].slice(0, 3);
        return { workspaces: { ...state.workspaces, [workspace]: { ...previous, recent } } };
      }),
      toggleRecent: workspace => set(state => {
        const previous = state.workspaces[workspace] ?? defaultLauncherPreferences;
        return {
          workspaces: { ...state.workspaces, [workspace]: { ...previous, showRecent: !previous.showRecent } },
        };
      }),
    }),
    { name: 'octipus-desktop-launcher' },
  ),
);
