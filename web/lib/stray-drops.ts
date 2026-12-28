/**
 * A webview opens a file or a link dropped where nothing takes it in place of
 * the app, and the desktop window has no way back. Returns the way to stop.
 * Drops on an embedded frame do not get here; the shell refuses files there
 * (`no-file-pages` in `web/src-tauri/src/lib.rs`).
 */
export function refuseStrayDrops(): () => void {
  const refuse = (event: DragEvent) => {
    const { target, dataTransfer } = event;
    if (event.defaultPrevented || !dataTransfer) return;
    const files = dataTransfer.types.includes('Files');
    if (!files && !dataTransfer.types.includes('text/uri-list')) return;
    // A file picker takes a file, and a text field the text of a link.
    if (target instanceof HTMLInputElement && (target.type === 'file') === files) return;
    if (!files && (target instanceof HTMLTextAreaElement || (target instanceof HTMLElement && target.isContentEditable))) return;
    event.preventDefault();
    dataTransfer.dropEffect = 'none';
  };
  window.addEventListener('dragover', refuse);
  window.addEventListener('drop', refuse);
  return () => { window.removeEventListener('dragover', refuse); window.removeEventListener('drop', refuse); };
}
