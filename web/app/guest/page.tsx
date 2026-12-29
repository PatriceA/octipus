'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Loader2 } from 'lucide-react';
import { useEffect, useState } from 'react';
import { useLocation } from 'react-router-dom';
import { PRIMARY } from '@/components/business/common';
import { Markdown } from '@/components/ui/markdown-renderer';
import { getApiUrl } from '@/lib/api';

interface GuestView {
  title: string | null;
  expiresAt: string;
  messages: { from: 'owner' | 'assistant' | 'guest'; text: string; at: string }[];
  truncated: boolean;
  waiting: { text: string; at: string }[];
}

class GuestError extends Error {
  constructor(message: string, readonly status: number) { super(message); }
}

/**
 * A plain request: the link's token is the only credential, so no sign-in
 * cookie, account token or workspace header goes with it.
 */
async function guestFetch<T>(token: string, path: string, body?: unknown): Promise<T> {
  const response = await fetch(`${getApiUrl()}/guest/${path}`, {
    method: body ? 'POST' : 'GET',
    headers: { 'x-octipus-guest': token, ...(body ? { 'content-type': 'application/json' } : {}) },
    body: body ? JSON.stringify(body) : undefined,
    credentials: 'omit',
    cache: 'no-store',
    referrerPolicy: 'no-referrer',
  });
  const data = await response.json().catch(() => null) as { error?: string } | null;
  if (!response.ok) throw new GuestError(data?.error ?? `The server answered ${response.status}.`, response.status);
  return data as T;
}

const when = (iso: string) => new Date(iso).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
const FROM = { owner: 'Owner', assistant: 'Assistant', guest: 'Guest' } as const;

function useNoIndex() {
  useEffect(() => {
    const tags = [['robots', 'noindex, nofollow'], ['referrer', 'no-referrer']].map(([name, content]) => {
      const tag = document.createElement('meta');
      tag.name = name;
      tag.content = content;
      document.head.appendChild(tag);
      return tag;
    });
    return () => tags.forEach(tag => tag.remove());
  }, []);
}

/**
 * `/guest#<token>`: a conversation someone shared, read without an account
 * (docs/GUEST-LINKS.md). The token stays after the `#`, so it is in no server
 * log and no referrer.
 */
export default function GuestPage() {
  const token = useLocation().hash.slice(1);
  const queryClient = useQueryClient();
  const [draft, setDraft] = useState('');
  useNoIndex();
  const view = useQuery({
    queryKey: ['guest', token],
    queryFn: () => guestFetch<GuestView>(token, 'session'),
    enabled: !!token,
    retry: false,
    refetchInterval: query => (query.state.error as GuestError | null)?.status === 404 ? false : 10_000,
  });
  const leave = useMutation({
    mutationFn: (content: string) => guestFetch(token, 'messages', { content }),
    onSuccess: () => {
      setDraft('');
      return queryClient.invalidateQueries({ queryKey: ['guest', token] });
    },
  });

  const dead = !token || (view.error as GuestError | null)?.status === 404;
  if (dead || (view.error && !view.data)) {
    return (
      <main className="min-h-dvh flex items-center justify-center p-6 font-sans">
        <p role="alert" className="text-on-surface-variant max-w-md text-center">
          {dead ? 'This link does not work. It may have expired or been turned off.' : view.error!.message}
        </p>
      </main>
    );
  }
  if (!view.data) {
    return <main className="min-h-dvh flex items-center justify-center"><Loader2 aria-label="Loading" className="w-6 h-6 animate-spin text-on-surface-variant" /></main>;
  }
  const { title, expiresAt, messages, truncated, waiting } = view.data;

  return (
    <main className="h-dvh overflow-y-auto bg-surface-container-low px-3 py-6 sm:px-8 font-sans text-on-surface">
      <div className="mx-auto w-full max-w-2xl space-y-4">
        <header>
          <h1 className="text-2xl font-serif wrap-anywhere">{title || 'Untitled conversation'}</h1>
          <p className="text-sm text-on-surface-variant mt-1">
            A shared conversation you can read. This link works until {when(expiresAt)}, unless the owner turns it off.
          </p>
          {view.error && <p role="alert" className="text-sm text-error mt-1">Could not refresh: {view.error.message}</p>}
        </header>
        {truncated && <p className="text-sm text-on-surface-variant">Older messages are not shown.</p>}
        {messages.length === 0 && <p className="text-sm text-on-surface-variant">No messages yet.</p>}
        <ol className="space-y-3" aria-label="Messages">
          {messages.map((message, index) => (
            <li key={`${message.at}-${index}`} className={`rounded-xl border border-outline-variant/50 p-3 ${message.from === 'assistant' ? 'bg-surface' : 'bg-surface-container-high'}`}>
              <p className="text-[11px] text-on-surface-variant mb-1">{FROM[message.from]} · {when(message.at)}</p>
              {/* Someone else's text, shown to a stranger: no image loads, nothing links back into this install. */}
              <Markdown content={message.text} untrusted className="wrap-anywhere" />
            </li>
          ))}
          {waiting.map((message, index) => (
            <li key={`waiting-${message.at}-${index}`} className="rounded-xl border border-dashed border-outline-variant p-3">
              <p className="text-[11px] text-on-surface-variant mb-1">Guest · waiting for the owner</p>
              <p className="text-sm whitespace-pre-wrap wrap-anywhere">{message.text}</p>
            </li>
          ))}
        </ol>
        <form className="space-y-2" onSubmit={event => {
          event.preventDefault();
          if (draft.trim()) leave.mutate(draft);
        }}>
          <label htmlFor="guest-message" className="block text-sm font-medium">Leave a message</label>
          <textarea id="guest-message" value={draft} maxLength={4000} rows={3}
            onChange={event => setDraft(event.target.value)}
            className="w-full rounded-md border border-outline-variant bg-surface px-3 py-2 text-sm" />
          <p className="text-xs text-on-surface-variant">
            The owner reads it first and decides whether to send it to the assistant. Anyone with this link can see the conversation.
          </p>
          {leave.error && <p role="alert" className="text-sm text-error">{leave.error.message}</p>}
          <button type="submit" className={PRIMARY} disabled={leave.isPending || !draft.trim()}>Send to the owner</button>
        </form>
      </div>
    </main>
  );
}
