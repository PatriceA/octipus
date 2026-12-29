'use client';

import { CheckCircle2, Loader2 } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { useLocation } from 'react-router-dom';
import { CARD, PRIMARY } from '@/components/business/common';
import { Markdown } from '@/components/ui/markdown-renderer';
import { ApiError, getApiUrl } from '@/lib/api';
import { cn } from '@/lib/utils';

/** `guest`: a guest wrote it, and the owner sent it on. */
interface GuestMessage { id: string; role: 'user' | 'assistant'; content: string; createdAt: string; guest?: boolean }
/** A message left through this link that the owner has not decided yet. */
interface WaitingMessage { id: string; content: string; createdAt: string }
interface GuestView { title: string | null; expiresAt: string; messages: GuestMessage[]; waiting: WaitingMessage[] }

/** How often the page asks for what came since. */
const POLL_MS = 4000;
const NAME_KEY = 'octipus.guest.name';
/** Guests' text is never a link into this install and loads no image. */
const NO_IMAGES = { image: () => null };

/**
 * A plain request: the link's token, in a header, is the only credential, so
 * no sign-in cookie, account token or workspace header goes with it.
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
  if (!response.ok) throw new ApiError(data?.error ?? `The server answered ${response.status}.`, response.status);
  return data as T;
}

/**
 * `/guest#<token>`: a chat its owner shared read-only (ecosystem plan E3). No
 * sign-in: the link is the credential, and it ends after at most 24 hours. It
 * shows the chat's words, never its tools or files. A guest's message waits
 * for the owner, who sends it on or dismisses it; it never reaches the agent
 * by itself. The token stays after the `#`, so it is in no server log and no
 * referrer.
 */
function merge(known: GuestMessage[], more: GuestMessage[]): GuestMessage[] {
  const byId = new Map(known.map(m => [m.id, m]));
  for (const m of more) byId.set(m.id, m);
  const key = (m: GuestMessage) => `${m.createdAt}\u0000${m.id}`;
  return [...byId.values()].sort((a, b) => (key(a) < key(b) ? -1 : key(a) > key(b) ? 1 : 0));
}

export default function GuestPage() {
  const token = useLocation().hash.slice(1);
  // Another link opened in this tab starts from nothing.
  return <SharedChat key={token} token={token} />;
}

function SharedChat({ token }: { token: string }) {
  const [view, setView] = useState<GuestView | null>(null);
  const [state, setState] = useState<'loading' | 'open' | 'gone'>(token ? 'loading' : 'gone');
  const [name, setName] = useState(() => localStorage.getItem(NAME_KEY) ?? '');
  const [text, setText] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [sent, setSent] = useState(false);
  const last = useRef<string | null>(null);
  const bottom = useRef<HTMLDivElement>(null);

  // The link stays out of what this page sends elsewhere (links in the chat).
  useEffect(() => {
    const meta = document.createElement('meta');
    meta.name = 'referrer';
    meta.content = 'no-referrer';
    document.head.append(meta);
    const robots = document.createElement('meta');
    robots.name = 'robots';
    robots.content = 'noindex, nofollow';
    document.head.append(robots);
    return () => { meta.remove(); robots.remove(); };
  }, []);

  useEffect(() => {
    let stopped = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    if (!token) return;
    const read = async () => {
      try {
        const after = last.current ? `?after=${encodeURIComponent(last.current)}` : '';
        const next = await guestFetch<GuestView>(token, `session${after}`);
        if (stopped) return;
        // A later read repeats the minute before its cursor (a reply saved
        // late is not skipped), so messages merge by id, in the server's order.
        setView(prev => {
          const messages = after && prev ? merge(prev.messages, next.messages) : next.messages;
          const newest = messages.at(-1);
          if (newest) last.current = newest.id;
          return { ...next, messages };
        });
        setState('open');
      } catch (err) {
        if (stopped) return;
        // Revoked, expired or turned off: the page says so and stops asking.
        if (err instanceof ApiError && err.status === 404) {
          setState('gone');
          return;
        }
      }
      if (!stopped) timer = setTimeout(() => void read(), POLL_MS);
    };
    void read();
    return () => { stopped = true; clearTimeout(timer); };
  }, [token]);

  const count = (view?.messages.length ?? 0) + (view?.waiting.length ?? 0);
  useEffect(() => { bottom.current?.scrollIntoView({ block: 'end' }); }, [count]);

  if (state === 'loading') {
    return <main className="min-h-screen flex items-center justify-center"><Loader2 className="w-6 h-6 animate-spin text-on-surface-variant" /></main>;
  }
  if (state === 'gone' || !view) {
    return (
      <main className="min-h-screen flex items-center justify-center p-6">
        <p className="text-on-surface-variant" data-testid="guest-gone">This shared chat is not available. The link may have expired or been withdrawn.</p>
      </main>
    );
  }

  const leave = async () => {
    setBusy(true);
    setError(null);
    try {
      const { id } = await guestFetch<{ id: string }>(token, 'messages', { name: name.trim() || undefined, content: text });
      localStorage.setItem(NAME_KEY, name.trim());
      // Shown at once; the next read has it as the server kept it.
      const left = { id, content: text.trim(), createdAt: new Date().toISOString() };
      setText('');
      setSent(true);
      setView(v => v && { ...v, waiting: [...v.waiting.filter(m => m.id !== id), left] });
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Your message could not be sent.');
    } finally {
      setBusy(false);
    }
  };

  const ends = new Date(view.expiresAt);
  return (
    <main className="min-h-dvh flex justify-center bg-surface-container-low px-3 py-6 sm:p-8 font-sans">
      <div className="w-full min-w-0 max-w-3xl flex flex-col gap-4">
        <header>
          <h1 className="text-2xl font-serif text-on-surface wrap-anywhere">{view.title || 'Shared chat'}</h1>
          <p className="text-sm text-on-surface-variant mt-1">
            Shared with you read-only until {ends.toLocaleString()}. It shows new messages as they come.
          </p>
        </header>
        <ol className="flex flex-col gap-3" aria-label="Messages">
          {view.messages.length === 0 && <li className="text-sm text-on-surface-variant">No messages yet.</li>}
          {view.messages.map(m => (
            <li key={m.id} className={cn(CARD, 'p-3 sm:p-4 min-w-0 wrap-anywhere', m.role === 'user' ? 'self-end max-w-[85%] bg-primary/5' : 'self-start w-full')}>
              <p className="text-[11px] font-medium text-on-surface-variant mb-1">{m.guest ? 'Guest' : m.role === 'user' ? 'Owner' : 'Agent'}</p>
              {m.role === 'assistant'
                ? <Markdown content={m.content} untrusted listing={NO_IMAGES} />
                : <p className="text-sm whitespace-pre-wrap">{m.content}</p>}
            </li>
          ))}
        </ol>
        {view.waiting.length > 0 && (
          <ol className="flex flex-col gap-2" aria-label="Waiting for the owner">
            {view.waiting.map(m => (
              <li key={m.id} className="self-end max-w-[85%] min-w-0 wrap-anywhere rounded-lg border border-dashed border-outline-variant p-3">
                <p className="text-[11px] font-medium text-on-surface-variant mb-1">Waiting for the owner</p>
                <p className="text-sm whitespace-pre-wrap">{m.content}</p>
              </li>
            ))}
          </ol>
        )}
        <div ref={bottom} />
        <form className={cn(CARD, 'p-3 sm:p-4 flex flex-col gap-2')} onSubmit={(e) => { e.preventDefault(); void leave(); }}>
          <p className="text-sm text-on-surface">Leave a message for the owner</p>
          <p className="text-xs text-on-surface-variant">It does not go to the agent. The owner reads it and decides whether to pass it on.</p>
          <input aria-label="Your name" placeholder="Your name (optional)" maxLength={60} value={name}
            onChange={e => setName(e.target.value)} disabled={busy}
            className="rounded-md border border-outline-variant bg-surface px-3 py-2 text-sm" />
          <textarea aria-label="Your message" placeholder="Your message" maxLength={4000} rows={3} value={text}
            onChange={e => { setText(e.target.value); setSent(false); }} disabled={busy}
            className="rounded-md border border-outline-variant bg-surface px-3 py-2 text-sm" />
          {error && <p role="alert" className="text-sm text-error">{error}</p>}
          <div className="flex items-center gap-3">
            <button type="submit" className={PRIMARY} disabled={busy || !text.trim()}>Send to the owner</button>
            {sent && <span className="flex items-center gap-1 text-sm text-on-surface" role="status"><CheckCircle2 className="w-4 h-4 text-tertiary" />Sent. It waits for the owner.</span>}
          </div>
        </form>
      </div>
    </main>
  );
}
