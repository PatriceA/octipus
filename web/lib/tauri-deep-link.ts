/**
 * The desktop app's `octipus://` links (`web/src-tauri/src/links.rs`). Desktop
 * only; the Tauri API is imported on demand.
 */

/** The page of a link not opened yet, once. */
export async function takeDeepLink(): Promise<string | null> {
  const { invoke } = await import('@tauri-apps/api/core');
  return invoke<string | null>('take_link');
}

/** Resolves once new links are heard, with the way to stop. */
export async function onDeepLink(arrived: () => void): Promise<() => void> {
  const { listen } = await import('@tauri-apps/api/event');
  return listen('deep-link:open', arrived);
}
