/**
 * Copy text to the clipboard; rejects when the browser refuses.
 *
 * Browsers offer `navigator.clipboard` on https:// and localhost only. An
 * install opened over plain http (a LAN address) copies through a hidden
 * text field instead.
 */
export async function copyText(text: string): Promise<void> {
  if (navigator.clipboard) {
    try {
      await navigator.clipboard.writeText(text);
      return;
    } catch (error) {
      console.warn('The clipboard refused; copying through a text field', error);
    }
  }
  const focused = document.activeElement;
  const field = document.createElement('textarea');
  field.value = text;
  field.readOnly = true;
  field.style.position = 'fixed';
  field.style.opacity = '0';
  // Inside an open dialog: its focus trap takes the focus back from outside.
  (focused?.closest('[role="dialog"]') ?? document.body).appendChild(field);
  field.focus({ preventScroll: true });
  field.select();
  try {
    if (!document.execCommand('copy')) throw new Error('the browser did not allow it');
  } finally {
    field.remove();
    if (focused instanceof HTMLElement) focused.focus({ preventScroll: true });
  }
}
