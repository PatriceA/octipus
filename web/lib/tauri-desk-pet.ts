/**
 * The desktop app's desk pet (`web/src-tauri/src/desk_pet.rs`): the main window
 * says how the companion looks and switches the pet, the pet's own window draws
 * what it is told. Desktop only; the Tauri API is imported on demand.
 */
import type { CompanionAppearance, CompanionState } from '../../src/shared/companion';
import type { CompanionCharacterPreference } from '@/components/companion/desktop-presence-store';

/** How the companion looks, from the main window. */
export interface DeskPetLook {
  state: CompanionState;
  appearance: CompanionAppearance | null;
  character: CompanionCharacterPreference;
  motion: boolean;
}

/** What the pet's window draws. */
export interface DeskPetView extends DeskPetLook {
  /** Things waiting for the user. */
  waiting: number;
  /** Asleep in a corner. */
  asleep: boolean;
  /** The window is not see-through here, so the page fills it. */
  solid: boolean;
}

/** Whether the pet is on, and what this computer can do with it. */
export interface DeskPetStatus {
  on: boolean;
  /** It can stay on top, go to a corner and remember its place. */
  placed: boolean;
  /** It can tell that another app is full-screen. */
  seesFullscreen: boolean;
}

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<T>(command, args);
}

export const updateDeskPet = (look: DeskPetLook) => call<void>('desk_pet_update', { look });
export const readDeskPetStatus = () => call<DeskPetStatus>('desk_pet_status');
export const setDeskPet = (on: boolean) => call<void>('desk_pet_set', { on });

/** `null` until the main window has been heard. */
export const readDeskPetView = () => call<DeskPetView | null>('desk_pet_view');
/** Show what waits for the user, or the app. */
export const openFromDeskPet = () => call<void>('desk_pet_open');
/** Hand the pet's window to the system to move; call while the button is down. */
export const dragDeskPet = () => call<void>('desk_pet_drag');

/** Called on each change. Resolves with the way to stop. */
export async function onDeskPetView(changed: (view: DeskPetView) => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  return listen<DeskPetView>('desk-pet:view', (event) => changed(event.payload));
}

/** For the settings: the tray switched the pet. Resolves with the way to stop. */
export async function onDeskPetSwitched(changed: (on: boolean) => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  return listen<boolean>('desk-pet:changed', (event) => changed(event.payload));
}
