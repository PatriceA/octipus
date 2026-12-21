import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export type PaneLayout = 'tiles' | 'floating';
export interface PaneBounds { x: number; y: number; width: number; height: number }

export interface Pane {
  id: string;
  href: string;
  bounds?: PaneBounds;
}

interface PaneState {
  desks: Record<string, Pane[]>;
  layouts: Record<string, PaneLayout>;
  setLayout: (desk: string, layout: PaneLayout) => void;
  setPanes: (desk: string, panes: Pane[] | ((previous: Pane[]) => Pane[])) => void;
}

export const usePaneStore = create<PaneState>()(
  persist(
    set => ({
      desks: {},
      layouts: {},
      setLayout: (desk, layout) => set(state => ({ layouts: { ...state.layouts, [desk]: layout } })),
      setPanes: (desk, panes) => set(state => ({ desks: {
        ...state.desks,
        [desk]: typeof panes === 'function' ? panes(state.desks[desk] ?? []) : panes,
      } })),
    }),
    { name: 'octipus-desktop-panes' },
  ),
);
