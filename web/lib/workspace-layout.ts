import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export type SessionDensity = 'comfortable' | 'compact';

interface WorkspaceLayout {
  sessionDensity: SessionDensity;
  setSessionDensity: (sessionDensity: SessionDensity) => void;
}

export const useWorkspaceLayout = create<WorkspaceLayout>()(
  persist(
    (set) => ({
      sessionDensity: 'comfortable',
      setSessionDensity: (sessionDensity) => set({ sessionDensity }),
    }),
    {
      name: 'octipus-workspace-layout',
      merge: (saved, current) => ({
        ...current,
        sessionDensity: (saved as Partial<WorkspaceLayout> | null)?.sessionDensity === 'compact'
          ? 'compact'
          : current.sessionDensity,
      }),
    },
  ),
);
