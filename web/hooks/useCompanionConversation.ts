import { useQuery } from '@tanstack/react-query';
import { useEffect, useRef, useState } from 'react';
import { api, ApiError } from '@/lib/api';

export type CompanionMessage = { id: string; role: string; content: string };
type ChatAnswer = { response: string; /** Only on a turn that did not succeed. */ outcome?: 'failed' | 'cancelled' };

/**
 * A message on its way. `sending`: the request runs. `running`: the server
 * said the turn still runs. `lost`: nobody knows; the text is back in the box.
 */
type Outgoing = { message: string; key: string; after: string | undefined; state: 'sending' | 'running' | 'lost' };

export const STILL_RUNNING = 'Companion is still working on this message. Its reply will appear here.';
const LOST = 'The connection was lost. Companion may be working on it already. Sending the same text again does not run it twice.';
// Not `crypto.randomUUID`: that one needs HTTPS, which an install at home may not have.
const newKey = () => Array.from(crypto.getRandomValues(new Uint32Array(4)), part => part.toString(36)).join('-');
const before = (message: string, typed: string) => typed.trim() ? `${message}\n${typed}` : message;

/** What the conversation holds since `after`. */
function since(messages: CompanionMessage[], after: string | undefined) {
  return messages.slice(messages.findIndex(message => message.id === after) + 1);
}
function stored(messages: CompanionMessage[], { message, after }: Pick<Outgoing, 'message' | 'after'>) {
  const news = since(messages, after);
  const at = news.findIndex(entry => entry.role === 'user' && entry.content.trim() === message);
  return { asked: at >= 0, answered: at >= 0 && news.slice(at).some(entry => entry.role === 'assistant') };
}

/** The last messages with this workspace's Companion, and sending one to it. */
export function useCompanionConversation({ workspaceId, sessionId, active, limit }: {
  workspaceId: string; sessionId: string | null | undefined; active: boolean; limit: number;
}) {
  const [text, setText] = useState('');
  const [outgoing, setOutgoing] = useState<Outgoing | null>(null);
  const [error, setError] = useState('');
  // Messages whose end is not known: sending one again takes the same key.
  const unsettled = useRef(new Map<string, Pick<Outgoing, 'message' | 'key' | 'after'>>());
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  const conversation = useQuery({
    queryKey: ['companion-messages', workspaceId, sessionId, limit],
    queryFn: () => api.get<{ messages: CompanionMessage[] }>(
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

  // A refresh brought the answer to a message whose request ended without one.
  if (outgoing && !sending && answered) {
    setOutgoing(null);
    if (outgoing.state === 'lost') {
      setError(current => current === LOST ? '' : current);
      setText(current => current === outgoing.message ? '' : current.startsWith(`${outgoing.message}\n`) ? current.slice(outgoing.message.length + 1) : current);
    }
  }

  async function send() {
    const message = text.trim();
    if (!sessionId || !message || sending) return;
    const intent = JSON.stringify([sessionId, message]);
    const earlier = unsettled.current.get(intent);
    // Once answered, the same words are a new message.
    const mine: Outgoing = { ...(earlier && !stored(messages, earlier).answered ? earlier
      : { message, key: newKey(), after: messages.at(-1)?.id }), state: 'sending' };
    unsettled.current.set(intent, mine);
    setOutgoing(mine);
    setText('');
    setError('');
    const giveBack = (reason: string, state: Outgoing | null) => {
      setError(reason);
      setText(current => before(message, current));
      setOutgoing(state);
    };
    try {
      const answer = await api.post<ChatAnswer>('/chat', { sessionId, message, outputMode: 'inline' }, { 'Idempotency-Key': mine.key });
      unsettled.current.delete(intent);
      // Its workspace is no longer the selected one: nothing here reads it.
      if (!mounted.current) return;
      const { data } = await conversation.refetch();
      const kept = !answer.outcome
        || since(data?.messages ?? [], mine.after).some(entry => entry.role === 'assistant' && entry.content.trim() === answer.response.trim());
      if (kept) setOutgoing(null);
      else giveBack(answer.response, null);
    } catch (reason) {
      if (!mounted.current) return;
      if (reason instanceof ApiError && reason.body.code === 'idempotency_in_progress') setOutgoing({ ...mine, state: 'running' });
      // Without an answer, or with one from a proxy, the turn may run.
      else if (!(reason instanceof ApiError) || [502, 503, 504].includes(reason.status)) giveBack(LOST, { ...mine, state: 'lost' });
      else {
        unsettled.current.delete(intent);
        giveBack(reason.message, null);
      }
      void conversation.refetch();
    }
  }

  return {
    conversation, messages, text, setText, error, setError, send, sending,
    /** Sent, and not in `messages` yet. */
    unsent: outgoing && outgoing.state !== 'lost' && !asked ? outgoing.message : null,
    /** The request ended before its turn did; the reply comes with a refresh. */
    stillRunning: outgoing?.state === 'running',
  };
}
