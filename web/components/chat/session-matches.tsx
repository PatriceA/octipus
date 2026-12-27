'use client';

import { keepPreviousData, useQuery } from '@tanstack/react-query';
import { useDebounced } from '@/components/business/common';
import { api } from '@/lib/api';

/** `GET /sessions/search`: the caller's chats with every word of a search, newest match first. */
interface SearchResponse {
  results: Array<{
    session: { id: string; title: string | null; updatedAt: string };
    /** How many messages match; `messages` holds the newest. */
    count: number;
    messages: Array<{ id: string; role: 'user' | 'assistant'; createdAt: string; snippet: Array<{ text: string; match: boolean }> }>;
  }>;
  hasMore: boolean;
}

const date = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' });

/** What was said in the chats: the messages that match `query`, below the sessions whose names do. */
export function SessionMatches({ workspaceId, query, listed, onOpen }: {
  workspaceId: string;
  query: string;
  /** Sessions the list above already shows for this query. */
  listed: ReadonlySet<string>;
  onOpen: (sessionId: string, messageId?: string) => void;
}) {
  const words = useDebounced(query.trim());
  const enabled = words.length >= 2;
  const found = useQuery({
    queryKey: ['session-search', workspaceId, words],
    enabled,
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return api.get<SearchResponse>(`/sessions/search?${new URLSearchParams({ q: words })}`, { retryRateLimit: false });
    },
    placeholderData: keepPreviousData,
    staleTime: 30_000,
    retry: false,
  });
  if (!enabled) return null;

  const results = (found.data?.results ?? []).filter(result => result.messages.length || !listed.has(result.session.id));
  return (
    <section aria-label="In conversations" className="mt-2 border-t border-outline-variant/60 pt-1">
      <h3 className="px-2 py-1 text-[10px] uppercase tracking-wider text-on-surface-variant">In conversations</h3>
      {found.isError ? (
        <p role="alert" className="px-2 py-2 text-xs text-error">
          Could not search the conversations: {found.error.message} <button type="button" className="underline" onClick={() => void found.refetch()}>Try again</button>
        </p>
      ) : !found.data ? <p role="status" className="px-2 py-2 text-xs text-on-surface-variant">Searching…</p>
        : !results.length ? <p role="status" className="px-2 py-2 text-xs text-on-surface-variant">No message contains this.</p>
          : results.map(({ session, count, messages }) => (
            <div key={session.id} className="my-1" data-search-session={session.id}>
              <button type="button" onClick={() => onOpen(session.id)}
                className="flex w-full items-baseline gap-2 rounded-xs px-2 py-1 text-left text-[13px] text-on-surface hover:bg-surface-container-low cursor-pointer">
                <span className="min-w-0 flex-1 truncate">{session.title || 'Untitled session'}</span>
                {count > messages.length && <span className="shrink-0 text-[10px] text-on-surface-variant">{count} messages</span>}
              </button>
              {messages.map(message => (
                <button key={message.id} type="button" onClick={() => onOpen(session.id, message.id)}
                  className="block w-full rounded-xs border-l-2 border-outline-variant/60 px-2 py-1 text-left text-[12px] text-on-surface-variant hover:border-l-primary hover:bg-surface-container-low cursor-pointer">
                  <span className="text-[10px]">{message.role === 'user' ? 'You' : 'Answer'} · {date.format(new Date(message.createdAt))}</span>
                  <span className="line-clamp-2 break-words">
                    {message.snippet.map((part, i) => part.match
                      ? <mark key={i} className="rounded-xs bg-primary-container text-on-surface">{part.text}</mark>
                      : <span key={i}>{part.text}</span>)}
                  </span>
                </button>
              ))}
            </div>
          ))}
      {found.data?.hasMore && !found.isError && <p className="px-2 py-1 text-[11px] text-on-surface-variant">There are more. Add a word to narrow the search.</p>}
    </section>
  );
}
