/**
 * A file dropped where nothing takes it makes a webview open that file in
 * place of the app, and the desktop window has no way back. Returns the way to stop.
 */
export function refuseStrayDrops(): () => void {
  const refuse = (event: DragEvent) => {
    const target = event.target;
    if (event.defaultPrevented || !event.dataTransfer?.types.includes('Files')
      || (target instanceof HTMLInputElement && target.type === 'file')) return;
    event.preventDefault();
    event.dataTransfer.dropEffect = 'none';
  };
  window.addEventListener('dragover', refuse);
  window.addEventListener('drop', refuse);
  return () => { window.removeEventListener('dragover', refuse); window.removeEventListener('drop', refuse); };
}
