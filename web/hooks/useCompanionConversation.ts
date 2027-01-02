import { useCompanionPage } from '@/components/companion/open-page';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useLayoutEffect, useState } from 'react';
import { useRestarting } from '@/components/chat/fresh-conversation';
import { useSessionValue } from '@/components/chat/use-session-value';
import { api, ApiError } from '@/lib/api';
import { useAnswerShownHere } from '@/lib/notified';

export type CompanionMessage = { id: string; role: string; content: string };
type ChatAnswer = { response: string; /** Only on a turn that did not succeed. */ outcome?: 'failed' | 'cancelled' };

/**
 * A message on its way. `sending`: the request runs. `running`: the server
 * said the turn still runs. `back`: the text is in the box again, with the
 * `reason` it is there. `after`: the last message before it, null when there
 * was none, undefined when they were not loaded.
 */
type Outgoing = { message: string; key: string; after: string | null | undefined; state: 'sending' | 'running' | 'back'; reason?: string };

export const STILL_RUNNING = 'Companion is still working on this message. Its reply will appear here.';
const LOST = 'The connection was lost. Companion may be working on it already.';
/** Only while the box holds that text: with a word more it is another message. */
const NOT_TWICE = ' Sending the same text again does not run it twice.';
// Not `crypto.randomUUID`: that one needs HTTPS, which an install at home may not have.
const newKey = () => Array.from(crypto.getRandomValues(new Uint32Array(4)), part => part.toString(36)).join('-');
const NOTHING: Record<string, Pick<Outgoing, 'message' | 'key' | 'after'>> = {};
const before = (message: string, typed: string) => typed.trim() ? `${message}\n${typed}` : message;

/** What the conversation holds since `after`. */
function since(messages: CompanionMessage[], after: Outgoing['after']) {
  return messages.slice(messages.findIndex(message => message.id === after) + 1);
}
function stored(messages: CompanionMessage[], { message, after }: Pick<Outgoing, 'message' | 'after'>) {
  const news = since(messages, after);
  const at = news.findIndex(entry => entry.role === 'user' && entry.content.trim() === message);
  return { asked: at >= 0, answered: at >= 0 && news.slice(at).some(entry => entry.role === 'assistant') };
}

/**
 * The last messages with this workspace's Companion, and sending one to it.
 * What is typed is a draft like the chat's: kept per user and workspace when
 * the page is left, together with the message on its way, and the setters stay
 * with the workspace they came from.
 */
export function useCompanionConversation({ workspaceId, sessionId, active, shown = active, limit, separateDraft, onOpenPage }: {
  workspaceId: string; sessionId: string | null | undefined; active: boolean; limit: number;
  /** Whether the user can see it; one that is not on screen leaves the answer to the notification. */
  shown?: boolean;
  /** Work requests have their own drafts, separate from the coordination composer. */
  separateDraft?: boolean;
  onOpenPage?: () => void;
}) {
  const openPage = useCompanionPage();
  const session = sessionId ?? null;
  const restarting = useRestarting(session);
  const [text, setText] = useSessionValue(separateDraft ? 'text' : 'companion-message', session, '');
  const [outgoing, setOutgoing] = useSessionValue<Outgoing | null>('companion-outgoing', session, null);
  const [error, setError] = useSessionValue('companion-error', session, '');
  // Messages whose end is not known: sending one again takes the same key.
  const [unsettled, setUnsettled] = useSessionValue('companion-unsettled', session, NOTHING);
  // The turn whose answer this conversation shows, while it is open and in
  // front. The message on its way outlives the page, so coming back to it
  // takes the turn up again, and `last` holds on once it is answered.
  const [last, setLast] = useState<{ session: string; key: string } | null>(null);
  useAnswerShownHere(shown ? outgoing?.key ?? (last?.session === session ? last?.key : null) : null, { focused: true });
  const cache = useQueryClient();
  const conversation = useQuery({
    queryKey: ['companion-messages', workspaceId, sessionId, limit],
    queryFn: () => api.get<{ messages: CompanionMessage[]; protectionLevel?: number }>(
      `/sessions/${encodeURIComponent(sessionId!)}/messages?roles=user,assistant&page=true&limit=${limit}`,
    ),
    enabled: active && !!sessionId,
    refetchInterval: active ? 15000 : false,
    // Another page may have sent something, such as a suggestion on Today.
    refetchOnMount: 'always',
    retry: false,
  });
  const messages = conversation.data?.messages ?? [];
  const sending = outgoing?.state === 'sending';
  const { asked, answered } = outgoing ? stored(messages, outgoing) : { asked: false, answered: false };
  // A full chat can open the same draft but cannot retry this turn's HTTP key.
  const retryMessage = separateDraft && outgoing?.state === 'back' && outgoing.reason === LOST ? outgoing.message : null;

  // A refresh brought the answer to a message whose request ended without one.
  // One that is back in the box goes from there too, before anybody can send
  // it again as a new message.
  const arrived = !sending && answered && (outgoing?.state === 'running' || outgoing?.after !== undefined) ? outgoing : null;
  useLayoutEffect(() => {
    if (!arrived) return;
    const { message, state, reason } = arrived;
    setOutgoing(null);
    if (state !== 'back') return;
    setError(current => current === reason ? '' : current);
    if (!(separateDraft && reason === LOST)) {
      setText(current => current === message ? '' : current.startsWith(`${message}\n`) ? current.slice(message.length + 1) : current);
    }
  }, [arrived, separateDraft, setError, setOutgoing, setText]);

  /** What the server has now. A page that was left, or its workspace, reads nothing. */
  async function refresh() {
    const queryKey = ['companion-messages', workspaceId, sessionId];
    await cache.invalidateQueries({ queryKey });
    return cache.getQueriesData<{ messages: CompanionMessage[] }>({ queryKey }).map(([, data]) => data?.messages ?? []);
  }

  async function send(message: string) {
    if (!sessionId || !message || sending || restarting) return;
    const earlier = unsettled[message];
    // Once answered, the same words are a new message.
    const known = !!earlier && earlier.after !== undefined && stored(messages, earlier).answered;
    const mine: Outgoing = { ...(earlier && !known ? earlier
      : { message, key: newKey(), after: conversation.data && (messages.at(-1)?.id ?? null) }), state: 'sending' };
    const settle = () => setUnsettled(({ [message]: _done, ...rest }) => rest);
    setUnsettled(current => ({ ...current, [message]: mine }));
    setOutgoing(mine);
    setLast({ session: sessionId, key: mine.key });
    if (text.trim() === message) setText('');
    setError('');
    const giveBack = (reason: string) => {
      setError(reason);
      if (!(separateDraft && reason === LOST)) setText(current => before(message, current));
      setOutgoing({ ...mine, state: 'back', reason });
    };
    try {
      const answer = await api.post<ChatAnswer>('/chat', { sessionId, message, outputMode: 'inline', turnId: mine.key }, { 'Idempotency-Key': mine.key });
      settle();
      const lists = await refresh();
      const kept = !answer.outcome || lists.some(list =>
        since(list, mine.after).some(entry => entry.role === 'assistant' && entry.content.trim() === answer.response.trim()));
      if (kept) setOutgoing(null);
      else giveBack(answer.response);
    } catch (reason) {
      if (reason instanceof ApiError && reason.body.code === 'idempotency_in_progress') setOutgoing({ ...mine, state: 'running' });
      // Without an answer, or with one from a proxy, the turn may run.
      else if (!(reason instanceof ApiError) || [502, 503, 504].includes(reason.status)) giveBack(LOST);
      else {
        settle();
        giveBack(reason.message);
      }
      void refresh();
    }
  }

  return {
    conversation, messages, text, setText, sending, restarting,
    send: () => {
      if (retryMessage !== null) return;
      if (sessionId && shown && !sending && !restarting && openPage(text)) {
        setText('');
        setError('');
        onOpenPage?.();
        return;
      }
      return send(text.trim());
    },
    retry: retryMessage === null ? null : () => send(retryMessage),
    error: error === LOST && unsettled[text.trim()] ? LOST + NOT_TWICE : error,
    /** Sent, and not in `messages` yet. */
    unsent: outgoing && outgoing.state !== 'back' && !asked ? outgoing.message : null,
    /** The request ended before its turn did; the reply comes with a refresh. */
    stillRunning: outgoing?.state === 'running',
  };
}
