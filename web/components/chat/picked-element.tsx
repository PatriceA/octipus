'use client';

import type { BrowserElementMessage } from '../../../src/shared/gateway-protocol';

/** A code fence longer than any run of backticks inside `text`. */
function fenced(language: string, text: string): string {
  const longest = Math.max(2, ...[...text.matchAll(/`+/g)].map(run => run[0].length));
  const fence = '`'.repeat(longest + 1);
  return `${fence}${language}\n${text}\n${fence}`;
}

/** The element as a part of a message. */
export function elementText({ url, selector, html, styles }: BrowserElementMessage): string {
  return [`Element picked on ${url}`, `Selector:\n${fenced('css', selector)}`, fenced('html', html),
    ...(styles ? [`Computed styles:\n${fenced('css', styles)}`] : [])].join('\n\n');
}

/** The screenshot of the element as a file, if one came with it. */
export function elementShot({ screenshot }: BrowserElementMessage): File | null {
  if (!screenshot) return null;
  const bytes = Uint8Array.from(atob(screenshot.slice(screenshot.indexOf(',') + 1)), c => c.charCodeAt(0));
  return new File([bytes], 'element.png', { type: 'image/png' });
}

/** An element picked in the browser extension, until it is added or dismissed. */
export function PickedElementCard({ element, onAdd, onDismiss }: { element: BrowserElementMessage; onAdd: () => void; onDismiss: () => void }) {
  return (
    <section aria-label="Picked element" className="mb-2 flex items-start gap-3 rounded-xs border border-outline-variant/30 bg-surface-container p-3 text-sm">
      {element.screenshot && <img src={element.screenshot} alt="Picked element" className="max-h-20 max-w-32 rounded border border-outline-variant/30 object-contain" />}
      <div className="min-w-0 flex-1">
        <p className="truncate font-medium text-on-surface" title={element.url}>Element picked on {element.title || element.url}</p>
        <p className="truncate font-mono text-xs text-on-surface-variant" title={element.selector}>{element.selector}</p>
        <p className="text-xs text-on-surface-variant">It is content from that page. Check it before you send.</p>
        <div className="mt-2 flex gap-2">
          <button type="button" onClick={onAdd} className="rounded-full bg-primary px-3 py-1 text-xs text-on-primary">Add to message</button>
          <button type="button" onClick={onDismiss} className="rounded-full px-3 py-1 text-xs text-on-surface-variant hover:bg-surface-container-highest">Dismiss</button>
        </div>
      </div>
    </section>
  );
}
