import { ExternalLink } from 'lucide-react';
import type { WebSourcesPreview } from '../../../src/shared/work-stream';

function sourceLink(value: string | undefined) {
  if (!value) return null;
  try {
    const url = new URL(value);
    return (url.protocol === 'https:' || url.protocol === 'http:') && !url.username && !url.password ? url : null;
  } catch {
    return null;
  }
}

function publishedDate(value: string | undefined) {
  if (!value) return null;
  const date = new Date(value);
  return Number.isNaN(date.valueOf()) ? null : date.toLocaleDateString(undefined, { timeZone: 'UTC' });
}

export function WebSources({ preview }: { preview: WebSourcesPreview }) {
  const title = preview.kind === 'snippets' ? 'Search snippets' : 'Page reads';
  return (
    <section aria-label={title} className="mt-1 space-y-2 rounded border border-outline-variant bg-surface-container-lowest px-3 py-2 text-xs">
      <h4 className="font-medium text-on-surface">{title}</h4>
      {preview.warning && <p className="wrap-anywhere text-on-surface">Warning · {preview.warning}</p>}
      {preview.rows.length > 0 && (
        <ul className="divide-y divide-outline-variant">
          {preview.rows.map(({ source, title, url, warning, error, publishedAt }, index) => {
            const link = sourceLink(url);
            const label = title || link?.hostname;
            const date = publishedDate(publishedAt);
            return (
              <li key={index} className="space-y-1 py-2 first:pt-0 last:pb-0">
                <div className="flex flex-wrap items-baseline gap-x-2 gap-y-1">
                  <span className="shrink-0 text-on-surface-variant">Source {source}</span>
                  {link ? (
                    <a href={link.href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer"
                      className="wrap-anywhere text-primary underline underline-offset-2 focus-visible:outline-2 focus-visible:outline-primary">
                      {label}<ExternalLink className="ml-1 inline h-3 w-3" aria-hidden />
                    </a>
                  ) : label && <span className="wrap-anywhere text-on-surface">{label}</span>}
                </div>
                {date && <p className="text-on-surface-variant">Published <time dateTime={publishedAt}>{date}</time></p>}
                {warning && <p className="wrap-anywhere text-on-surface">Warning · {warning}</p>}
                {error && <p className="wrap-anywhere text-error">Read failed · {error}</p>}
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
