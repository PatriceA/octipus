'use client';

/**
 * Look-around: the Companion's twice-daily suggestions of what to ask it
 * (`/companion/suggestions`). The switch sits with the supervision settings,
 * the cards on Today.
 */

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Lightbulb } from 'lucide-react';
import Link from 'next/link';
import { WorkspaceLink } from '@/components/desktop/session-link';
import { useState } from 'react';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { api } from '@/lib/api';

interface Suggestion { id: string; title: string; why: string; ask: string; link: string | null }
interface LookAround { enabled: boolean; lastRunAt: string | null; lastError: string | null; suggestions: Suggestion[] }

const message = (error: unknown) => (error instanceof Error ? error.message : String(error));

function useLookAround(workspaceId: string) {
  return useQuery({
    queryKey: ['companion-suggestions', workspaceId],
    queryFn: () => api.get<LookAround>('/companion/suggestions'),
    refetchInterval: 5 * 60_000,
    retry: false,
  });
}

export function LookAroundSwitch({ workspaceId }: { workspaceId: string }) {
  const cache = useQueryClient();
  const found = useLookAround(workspaceId);
  const save = useMutation({
    mutationFn: (enabled: boolean) => api.put('/companion/suggestions', { enabled }),
    onSettled: () => cache.invalidateQueries({ queryKey: ['companion-suggestions', workspaceId] }),
  });
  if (!found.data) return found.error ? <p role="alert" className="text-sm text-error">Look-around: {message(found.error)}</p> : null;
  return (
    <section className="space-y-2 rounded-xs border border-outline-variant p-4" aria-label="Look-around suggestions">
      <label className="flex items-center gap-2">
        <input type="checkbox" checked={found.data.enabled} disabled={save.isPending} onChange={event => save.mutate(event.target.checked)} />
        Look around twice a day and suggest things to ask
      </label>
      <p className="text-xs text-on-surface-variant">
        Each time is one call to the supervisor model, paid like your own chats. It reads your open goals and to-dos and the titles of the week’s conversations,
        leaving out protected ones, and it can change nothing. Suggestions appear on Today. It needs background supervision to be enabled, and rests in quiet hours.
      </p>
      {save.error && <p role="alert" className="text-sm text-error">{message(save.error)}</p>}
      {found.data.enabled && found.data.lastError && <p role="alert" className="text-sm text-error">The last look-around failed: {found.data.lastError}</p>}
    </section>
  );
}

/** The open cards. Nothing at all when there are none. */
export function TodaySuggestions({ workspaceId }: { workspaceId: string }) {
  const cache = useQueryClient();
  const found = useLookAround(workspaceId);
  const session = useCompanionChat().data?.supervisorSessionId;
  const [sent, setSent] = useState<{ title: string; failed?: string; ask: string }[]>([]);
  const [error, setError] = useState<string | null>(null);
  const decide = useMutation({
    mutationFn: async ({ card, action }: { card: Suggestion; action: 'accept' | 'dismiss' }) => {
      const answer = await api.post<{ ask: string }>(`/companion/suggestions/${card.id}`, { action });
      if (action === 'dismiss') return;
      setSent(before => [...before, { title: card.title, ask: answer.ask }]);
      // The turn can take minutes and runs on if the page is left: not awaited.
      const failed = (reason: string) => setSent(before => before.map(entry => (entry.title === card.title ? { ...entry, failed: reason } : entry)));
      void api.post<{ response: string; outcome?: string }>('/chat', { sessionId: session, message: answer.ask, outputMode: 'inline' })
        // A refused or failed turn is answered too.
        .then(turn => { if (turn.outcome) failed(turn.response); }, reason => failed(message(reason)));
    },
    onMutate: () => setError(null),
    onError: reason => setError(message(reason)),
    onSettled: () => cache.invalidateQueries({ queryKey: ['companion-suggestions', workspaceId] }),
  });
  const cards = found.data?.suggestions ?? [];
  if (cards.length === 0 && sent.length === 0) return null;
  return (
    <section className="today-section" aria-labelledby="today-suggestions-title" data-testid="today-suggestions">
      <div className="today-section-head">
        <h2 id="today-suggestions-title"><Lightbulb className="h-[18px] w-[18px] text-primary" aria-hidden />Suggestions</h2>
        <Link href="/companion?view=supervision" className="today-more">Settings</Link>
      </div>
      {error && <p role="alert" className="mb-2 text-sm text-error">{error}</p>}
      <ul className="space-y-2">
        {sent.map(entry => (
          <li key={entry.title} className="rounded-lg border border-outline-variant p-3 text-sm" role="status">
            {entry.failed ? <span className="text-error">“{entry.ask}” was not done: {entry.failed}</span>
              : <>Asked: “{entry.ask}” {session && <WorkspaceLink className="underline" href={`/chat?session=${session}`}>Open chat</WorkspaceLink>}</>}
          </li>
        ))}
        {cards.map(card => (
          <li key={card.id} className="space-y-1.5 rounded-lg border border-outline-variant p-3 text-sm" aria-label={card.title}>
            <p className="font-medium text-on-surface">{card.title}</p>
            {card.why && <p className="text-on-surface-variant">{card.why}</p>}
            {/* Shown in full: it is sent as the owner's own words. */}
            <p className="border-l-2 border-outline-variant pl-2 break-words">{card.ask}</p>
            <div className="flex flex-wrap items-center gap-2">
              <button type="button" className="todo-tool" disabled={!session || decide.isPending} onClick={() => decide.mutate({ card, action: 'accept' })}>Ask this</button>
              <button type="button" className="todo-tool" disabled={decide.isPending} onClick={() => decide.mutate({ card, action: 'dismiss' })}>Never suggest this</button>
              {card.link && <Link className="underline" href={card.link}>Open</Link>}
            </div>
          </li>
        ))}
      </ul>
    </section>
  );
}
