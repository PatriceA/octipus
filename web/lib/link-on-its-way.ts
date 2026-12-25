import { create } from 'zustand';

/**
 * True while `components/workspace-gate.tsx` holds a link back: its address
 * shows, but it is no page of the selected workspace yet.
 */
export const useLinkOnItsWay = create<{ waiting: boolean }>()(() => ({ waiting: false }));
