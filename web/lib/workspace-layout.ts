import { create } from 'zustand';
import { persist } from 'zustand/middleware';

type Layout = 'classic' | 'desktop';

interface WorkspaceLayout {
  layout: Layout;
  setLayout: (layout: Layout) => void;
}

export const useWorkspaceLayout = create<WorkspaceLayout>()(
  persist(
    (set) => ({ layout: 'classic', setLayout: (layout) => set({ layout }) }),
    { name: 'octipus-workspace-layout' },
  ),
);
