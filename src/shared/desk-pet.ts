/**
 * The desktop app's desk pet (`web/components/desk-pet`): what its badge and
 * label say, and whether the pointer on it was a click or a drag. Where the
 * window is and when it exists is decided natively
 * (`web/src-tauri/src/desk_pet.rs`).
 */

/** The phone app is the same web app in a Tauri shell, with no pet to switch. */
export function canHaveDeskPet(userAgent: string): boolean {
  return !/Android|iPhone|iPad/.test(userAgent);
}

/** Pixels the pointer moves before a press on the pet is a drag. */
const DRAG_PX = 4;

export function isDrag(from: { x: number; y: number }, to: { x: number; y: number }): boolean {
  return Math.hypot(to.x - from.x, to.y - from.y) >= DRAG_PX;
}

/** The number on the badge; none while nothing waits. */
export function deskPetBadge(waiting: number): string | null {
  if (waiting <= 0) return null;
  return waiting > 9 ? '9+' : String(waiting);
}

/** What a click does, for the tooltip and screen readers. */
export function deskPetLabel(waiting: number): string {
  if (waiting <= 0) return 'Open Octipus';
  return waiting === 1 ? '1 thing is waiting for you. Open it' : `${waiting} things are waiting for you. Open the first`;
}
