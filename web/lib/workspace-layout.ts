import { create } from 'zustand';
import { persist } from 'zustand/middleware';

type Layout = 'classic' | 'desktop';
export type SessionDensity = 'comfortable' | 'compact';

interface WorkspaceLayout {
  layout: Layout;
  setLayout: (layout: Layout) => void;
  sessionDensity: SessionDensity;
  setSessionDensity: (sessionDensity: SessionDensity) => void;
}

export const useWorkspaceLayout = create<WorkspaceLayout>()(
  persist(
    (set) => ({
      layout: 'classic',
      setLayout: (layout) => set({ layout }),
      sessionDensity: 'comfortable',
      setSessionDensity: (sessionDensity) => set({ sessionDensity }),
    }),
    { name: 'octipus-workspace-layout' },
  ),
);
