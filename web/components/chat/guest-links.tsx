'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Check, Copy, Loader2 } from 'lucide-react';
import { useState } from 'react';
import { api, ApiError } from '@/lib/api';
import { copyText } from '@/lib/clipboard';

// Guest links of one conversation (docs/GUEST-LINKS.md): the Share tool, where
// the owner makes and turns off links, and the guest messages that wait above
// the composer.

interface GuestLink { id: string; createdAt: string; expiresAt: string; lastReadAt: string | null }
interface Links { links: GuestLink[]; notice: string; unavailable: string | null }
/** `url` is set when the installation has a public address. */
interface NewLink { id: string; path: string; url: string | null }
interface Waiting { messages: { id: string; content: string; createdAt: string }[]; linked: boolean }

const linksKey = (sessionId: string) => ['guest-links', sessionId];
const waitingKey = (sessionId: string) => ['guest-messages', sessionId];
const when = (iso: string) => new Date(iso).toLocaleString(undefined, { dateStyle: 'medium', timeStyle: 'short' });
/** A conversation is stored with its first message; before that there is none to share. */
const notStored = (error: unknown) => error instanceof ApiError && error.status === 404;

/** Addresses someone outside this network cannot open. */
const isLocal = (link: string) =>
  /^(localhost|127\.|10\.|192\.168\.|172\.(1[6-9]|2\d|3[01])\.|\[::1\])|\.(local|lan|internal)$|^[^.[]+$/.test(new URL(link).hostname);

export function GuestShare({ sessionId }: { sessionId: string }) {
  const queryClient = useQueryClient();
  const [made, setMade] = useState<{ id: string; link: string } | null>(null);
  const [copied, setCopied] = useState<boolean | 'failed'>(false);
  const base = `/sessions/${sessionId}/guest-links`;
  const status = useQuery({ queryKey: linksKey(sessionId), queryFn: () => api.get<Links>(base), retry: false });
  const settled = () => Promise.all([
    queryClient.invalidateQueries({ queryKey: linksKey(sessionId) }),
    queryClient.invalidateQueries({ queryKey: waitingKey(sessionId) }),
  ]);
  const create = useMutation({
    mutationFn: () => api.post<NewLink>(base, {}),
    onSuccess: ({ id, path, url }) => {
      setCopied(false);
      setMade({ id, link: url ?? new URL(path, window.location.origin).href });
      return settled();
    },
  });
  const revoke = useMutation({
    mutationFn: (id: string) => api.delete(`${base}/${id}`),
    onSuccess: (_, id) => {
      setMade(current => current?.id === id ? null : current);
      return settled();
    },
  });

  if (status.isLoading) return <Loader2 className="w-4 h-4 animate-spin text-on-surface-variant" aria-label="Loading" />;
  if (!status.data) {
    return <p role="alert" className="text-sm text-on-surface-variant">
      {notStored(status.error) ? 'Send a first message; then you can share this conversation.' : status.error?.message}
    </p>;
  }
  const { links, notice, unavailable } = status.data;
  const failed = create.error ?? revoke.error;

  return (
    <div className="space-y-4">
      <div>
        <h3 className="text-sm font-semibold">Share with a guest link</h3>
        <p className="text-sm text-on-surface-variant mt-1">{notice}</p>
      </div>
      {failed && <p role="alert" className="text-sm text-error">{failed.message}</p>}
      {made && (
        <div className="rounded-xl border border-outline-variant/60 p-3 space-y-2">
          <label htmlFor="guest-link" className="block text-sm font-medium">Your link. Copy it now: it is not shown again.</label>
          <div className="flex gap-2">
            <input id="guest-link" readOnly value={made.link} onFocus={event => event.currentTarget.select()}
              className="flex-1 min-w-0 rounded-md bg-surface px-3 py-2 text-xs font-mono border border-outline-variant" />
            <button type="button" className="inline-flex items-center gap-1.5 rounded-md bg-primary px-3 py-2 text-sm text-on-primary"
              onClick={() => void copyText(made.link).then(() => setCopied(true), () => setCopied('failed'))}>
              {copied === true ? <Check className="w-4 h-4" aria-hidden /> : <Copy className="w-4 h-4" aria-hidden />}
              {copied === true ? 'Copied' : 'Copy'}
            </button>
          </div>
          {copied === 'failed' && <p role="alert" className="text-sm text-error">Could not copy. Select the link and copy it yourself.</p>}
          {made.link.startsWith('http://') && <p className="text-sm text-on-surface-variant">This address is not encrypted: others on the network can see the link and what it shows.</p>}
          {isLocal(made.link) && <p className="text-sm text-on-surface-variant">This address only works on your own network. Someone outside it cannot open the link.</p>}
        </div>
      )}
      {unavailable
        ? <p className="text-sm text-on-surface">{unavailable}</p>
        : <button type="button" disabled={create.isPending} onClick={() => { revoke.reset(); create.mutate(); }}
            className="rounded-full bg-primary px-4 py-2 text-sm font-medium text-on-primary disabled:opacity-50">
            Create a link for 24 hours
          </button>}
      {links.length > 0 && (
        <ul aria-label="Links that work" className="space-y-2">
          {links.map(link => (
            <li key={link.id} className="flex flex-wrap items-center gap-2 rounded-xl border border-outline-variant/60 px-3 py-2 text-sm">
              <span className="mr-auto text-on-surface-variant">
                Made {when(link.createdAt)}, works until {when(link.expiresAt)}.{' '}
                {link.lastReadAt ? `Last opened ${when(link.lastReadAt)}.` : 'Not opened yet.'}
              </span>
              <button type="button" disabled={revoke.isPending} onClick={() => { create.reset(); revoke.mutate(link.id); }}
                className="rounded-md border border-outline-variant px-3 py-1 hover:bg-surface-container-high">
                Turn off
              </button>
            </li>
          ))}
        </ul>
      )}
    </div>
  );
}

/**
 * What guests wrote and the owner has not sent or dismissed. It asks again
 * every 15 seconds while a link of this conversation works.
 */
export function GuestWaiting({ sessionId, readOnly }: { sessionId: string; readOnly: boolean }) {
  const queryClient = useQueryClient();
  const base = `/sessions/${sessionId}/guest-messages`;
  const waiting = useQuery({
    queryKey: waitingKey(sessionId),
    queryFn: () => api.get<Waiting>(base),
    retry: false,
    refetchInterval: query => query.state.data?.linked ? 15_000 : false,
  });
  const decide = useMutation({
    mutationFn: ({ id, send }: { id: string; send: boolean }) => send ? api.post(`${base}/${id}/send`, {}) : api.delete(`${base}/${id}`),
    onSettled: () => queryClient.invalidateQueries({ queryKey: waitingKey(sessionId) }),
  });

  if (waiting.error && !notStored(waiting.error) && !waiting.data) {
    return <p role="alert" className="px-3 py-1 text-xs text-error">Could not check for guest messages: {waiting.error.message}</p>;
  }
  const messages = waiting.data?.messages ?? [];
  if (messages.length === 0) return null;

  return (
    <section aria-label="Guest messages" className="mb-2 max-h-60 overflow-y-auto rounded-xl border border-outline-variant/60 bg-surface-container p-3 space-y-2">
      <p className="text-xs text-on-surface-variant">
        Waiting for you. Sending one runs it as your message, with your tools and permissions, and everyone with the link sees it and the answer.
      </p>
      {decide.error && <p role="alert" className="text-xs text-error">{decide.error.message}</p>}
      <ul className="space-y-2">
        {messages.map(message => (
          <li key={message.id} className="rounded-lg border border-dashed border-outline-variant p-2">
            <p className="text-[11px] text-on-surface-variant">A guest wrote, {when(message.createdAt)}</p>
            <p className="text-sm whitespace-pre-wrap wrap-anywhere">{message.content}</p>
            {!readOnly && <div className="mt-1 flex gap-2 text-xs">
              <button type="button" disabled={decide.isPending} onClick={() => decide.mutate({ id: message.id, send: true })}
                className="rounded-md bg-primary px-3 py-1 text-on-primary disabled:opacity-50">Send to the assistant</button>
              <button type="button" disabled={decide.isPending} onClick={() => decide.mutate({ id: message.id, send: false })}
                className="rounded-md border border-outline-variant px-3 py-1 hover:bg-surface-container-high disabled:opacity-50">Dismiss</button>
            </div>}
          </li>
        ))}
      </ul>
    </section>
  );
}
