import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export interface Pane {
  id: string;
  href: string;
}

interface PaneState {
  desks: Record<string, Pane[]>;
  setPanes: (desk: string, panes: Pane[]) => void;
}

export const usePaneStore = create<PaneState>()(
  persist(
    set => ({
      desks: {},
      setPanes: (desk, panes) => set(state => ({ desks: { ...state.desks, [desk]: panes } })),
    }),
    { name: 'octipus-desktop-panes' },
  ),
);
