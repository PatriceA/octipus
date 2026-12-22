import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export type PaneLayout = 'tiles' | 'floating';
export interface PaneBounds { x: number; y: number; width: number; height: number }

export interface Pane {
  id: string;
  href: string;
  bounds?: PaneBounds;
}

interface Arrangement {
  pattern: string;
  ids: string[];
}

interface PaneState {
  desks: Record<string, Pane[]>;
  layouts: Record<string, PaneLayout>;
  arrangements: Record<string, Arrangement>;
  pageBounds: Record<string, PaneBounds>;
  setLayout: (desk: string, layout: PaneLayout) => void;
  snapArrangement: (desk: string, arrangement: Arrangement, visible: string[]) => void;
  setPageBounds: (desk: string, bounds: PaneBounds) => void;
  setPanes: (desk: string, panes: Pane[] | ((previous: Pane[]) => Pane[])) => void;
}

const legacyDefaults: PaneBounds[] = [
  { x: 0.02, y: 0.06, width: 0.48, height: 0.9 },
  { x: 0.5, y: 0.06, width: 0.48, height: 0.9 },
  ...Array.from({ length: 10 }, (_, index) => ({
    x: 0.11 + index * 0.024, y: 0.1 + index * 0.012, width: 0.56, height: 0.73,
  })),
];

function hasLegacyDefault(bounds?: PaneBounds) {
  return bounds && legacyDefaults.some(slot => slot.x === bounds.x && slot.y === bounds.y
    && slot.width === bounds.width && slot.height === bounds.height);
}

export const usePaneStore = create<PaneState>()(
  persist(
    set => ({
      desks: {},
      layouts: {},
      arrangements: {},
      pageBounds: {},
      setLayout: (desk, layout) => set(state => ({ layouts: { ...state.layouts, [desk]: layout } })),
      snapArrangement: (desk, arrangement, visible) => set(state => {
        const arrangements = { ...state.arrangements, [desk]: arrangement };
        if (state.layouts[desk] !== 'floating') return { arrangements };
        // Apply the same non-overlapping geometry in Free placement. Keep
        // manual bounds for any window that is still off screen.
        const pageBounds = { ...state.pageBounds };
        if (visible.includes('main')) delete pageBounds[desk];
        const desks = {
          ...state.desks,
          [desk]: (state.desks[desk] ?? []).map(pane => visible.includes(pane.id) && pane.bounds
            ? { id: pane.id, href: pane.href } : pane),
        };
        return { arrangements, pageBounds, desks };
      }),
      setPageBounds: (desk, bounds) => set(state => ({ pageBounds: { ...state.pageBounds, [desk]: bounds } })),
      setPanes: (desk, panes) => set(state => ({ desks: {
        ...state.desks,
        [desk]: typeof panes === 'function' ? panes(state.desks[desk] ?? []) : panes,
      } })),
    }),
    { name: 'octipus-desktop-panes', version: 1, migrate: saved => {
      const state = saved as Partial<PaneState>;
      // Old builds assigned every pane a cascaded position, even before a window was moved.
      const desks = Object.fromEntries(Object.entries(state.desks ?? {}).map(([desk, panes]) => [
        desk, panes.map(pane => hasLegacyDefault(pane.bounds) ? { id: pane.id, href: pane.href } : pane),
      ]));
      return { ...state, desks };
    } },
  ),
);
