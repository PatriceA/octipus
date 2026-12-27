'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Copy, Loader2 } from 'lucide-react';
import { useState } from 'react';
import { api, getApiUrl } from '@/lib/api';
import { copyText } from '@/lib/clipboard';

interface FeedStatus { active: boolean; createdAt: string | null; lastReadAt: string | null }
/** `url` is set when the installation has a public address. */
interface NewLink { path: string; url: string | null }

const linkOf = ({ path, url }: NewLink) =>
  url ?? new URL(`${getApiUrl().replace(/\/+$/, '')}${path.replace(/^\/api/, '')}`, window.location.origin).href;

/** Addresses a calendar service on the internet cannot reach. */
const isLocal = (link: string) =>
  /^(localhost|127\.|10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.|\[::1\])|\.(local|lan|internal)$|^[^.[]+$/.test(new URL(link).hostname);

const when = (iso: string) => new Date(iso).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });

/**
 * The secret link a calendar app subscribes to (`/api/me/calendar-feed`). The
 * server keeps only its hash, so it is shown once, when it is made.
 */
export function CalendarFeedTab() {
  const queryClient = useQueryClient();
  const [link, setLink] = useState<string | null>(null);
  const [copied, setCopied] = useState<boolean | 'failed'>(false);
  const [confirm, setConfirm] = useState<'replace' | 'remove' | null>(null);

  const status = useQuery({ queryKey: ['calendar-feed'], queryFn: () => api.get<FeedStatus>('/me/calendar-feed') });
  const settled = () => {
    setConfirm(null);
    setCopied(false);
    return queryClient.invalidateQueries({ queryKey: ['calendar-feed'] });
  };
  const create = useMutation({
    mutationFn: () => api.post<NewLink>('/me/calendar-feed', {}),
    onSuccess: (made) => { setLink(linkOf(made)); return settled(); },
  });
  const remove = useMutation({
    mutationFn: () => api.delete('/me/calendar-feed'),
    onSuccess: () => { setLink(null); return settled(); },
  });
  // An earlier failure of the other action is not about this one.
  const run = (action: 'create' | 'remove') => {
    create.reset();
    remove.reset();
    if (action === 'create') create.mutate();
    else remove.mutate();
  };
  const busy = create.isPending || remove.isPending;
  const failed = status.error ?? create.error ?? remove.error;
  const feed = status.data;

  return (
    <div className="space-y-5 max-w-2xl">
      <div>
        <h2 className="text-lg font-extrabold tracking-tighter text-on-surface">Calendar feed</h2>
        <p className="text-sm text-on-surface-variant mt-1">
          See your dated to-dos, goals and scheduled runs in your own calendar app. To-dos and goals in shared spaces are not included.
        </p>
        <p className="text-sm text-on-surface mt-2">
          The app reads them from a secret link. <strong>Anyone who has the link can read the titles and times</strong>, without signing in.
          A calendar service you add it to, such as Google, keeps its own copy.
        </p>
      </div>

      {failed && <p role="alert" className="text-sm text-error">{failed.message}</p>}
      {status.isLoading && <Loader2 className="w-4 h-4 animate-spin text-on-surface-variant" aria-label="Loading" />}

      {link && (
        <div className="p-4 bg-surface-container-low rounded-lg space-y-3">
          <label htmlFor="calendar-feed-link" className="block text-sm font-medium text-on-surface">
            Your link. Copy it now: it is not shown again.
          </label>
          <div className="flex gap-2">
            <input
              id="calendar-feed-link"
              readOnly
              value={link}
              onFocus={(e) => e.currentTarget.select()}
              className="flex-1 min-w-0 rounded-md bg-surface px-3 py-2 text-xs font-mono text-on-surface border border-outline-variant"
            />
            <button
              type="button"
              className="inline-flex items-center gap-1.5 rounded-md bg-primary px-3 py-2 text-sm text-on-primary"
              onClick={() => void copyText(link).then(() => setCopied(true), () => setCopied('failed'))}
            >
              {copied === true ? <Check className="w-4 h-4" /> : <Copy className="w-4 h-4" />}
              {copied === true ? 'Copied' : 'Copy'}
            </button>
          </div>
          {copied === 'failed' && <p role="alert" className="text-sm text-error">Could not copy. Select the link and copy it yourself.</p>}
          {link.startsWith('http://') && (
            <p className="text-sm text-on-surface-variant">This address is not encrypted: others on the network can see the link and what it returns.</p>
          )}
          {isLocal(link) && (
            <p className="text-sm text-on-surface-variant">
              This address only works on your own network. An app on your computer can use it; a service such as Google Calendar cannot reach it.
            </p>
          )}
          <p className="text-sm text-on-surface-variant">
            Google Calendar: Other calendars → From URL. Apple Calendar: File → New Calendar Subscription. Outlook: Add calendar → Subscribe from web.
            The app decides how often it reads the link; Google can take several hours.
          </p>
        </div>
      )}

      {feed?.active && (
        <p className="text-sm text-on-surface-variant">
          A link made on {when(feed.createdAt!)} is active. {feed.lastReadAt ? `Last read ${when(feed.lastReadAt)}.` : 'Nothing has read it yet.'}
        </p>
      )}

      {feed && (confirm ? (
        <div role="group" aria-label="Confirm" className="flex flex-wrap items-center gap-2 text-sm">
          <span className="text-on-surface">Calendars that use the current link stop updating.</span>
          <button type="button" disabled={busy} className="rounded-md bg-error px-3 py-1.5 text-on-error"
            onClick={() => run(confirm === 'replace' ? 'create' : 'remove')}>
            {confirm === 'replace' ? 'Make a new link' : 'Remove the link'}
          </button>
          <button type="button" className="rounded-md px-3 py-1.5 text-on-surface-variant" onClick={() => setConfirm(null)}>Cancel</button>
        </div>
      ) : feed.active ? (
        <div className="flex flex-wrap gap-2 text-sm">
          <button type="button" disabled={busy} className="rounded-md border border-outline-variant px-3 py-1.5 text-on-surface" onClick={() => setConfirm('replace')}>
            New link
          </button>
          <button type="button" disabled={busy} className="rounded-md px-3 py-1.5 text-error" onClick={() => setConfirm('remove')}>
            Remove link
          </button>
        </div>
      ) : (
        <button type="button" disabled={busy} className="rounded-md bg-primary px-3 py-2 text-sm text-on-primary" onClick={() => run('create')}>
          Create link
        </button>
      ))}
    </div>
  );
}
