import { create } from 'zustand';
import { persist } from 'zustand/middleware';

export const characters = ['pebble', 'inky', 'pip'] as const;
export type CompanionCharacter = typeof characters[number];
export type CompanionCharacterPreference = 'account' | CompanionCharacter;
export type CompanionPosition = { x: number; y: number };
const defaultPosition = { x: 1, y: 1 };
interface CompanionPresence {
  shown: boolean;
  motion: boolean;
  updates: boolean;
  disabledWorkspaces: Record<string, boolean>;
  setMotion: (enabled: boolean) => void;
  setUpdates: (enabled: boolean) => void;
  setWorkspaceDisabled: (key: string, disabled: boolean) => void;
  character: CompanionCharacter;
  position: CompanionPosition;
  setShown: (shown: boolean) => void;
  setCharacter: (character: CompanionCharacter) => void;
  setPosition: (position: CompanionPosition) => void;
  resetPosition: () => void;
}
export const useDesktopCompanion = create<CompanionPresence>()(
  persist(set => ({
    shown: true,
    motion: true,
    updates: true,
    disabledWorkspaces: {},
    setMotion: motion => set({ motion }),
    setUpdates: updates => set({ updates }),
    setWorkspaceDisabled: (key, disabled) => set(state => ({
      disabledWorkspaces: { ...state.disabledWorkspaces, [key]: disabled },
    })),
    character: 'pebble',
    position: defaultPosition,
    setShown: shown => set({ shown }),
    setCharacter: character => set({ character }),
    setPosition: position => set({ position }),
    resetPosition: () => set({ position: defaultPosition }),
  }), {
    name: 'octipus-desktop-companion',
    version: 1,
    migrate: stored => {
      const previous = stored as Partial<CompanionPresence>;
      return { ...previous, character: characters.find(value => value === previous?.character) ?? 'pebble' };
    },
  }),
);
