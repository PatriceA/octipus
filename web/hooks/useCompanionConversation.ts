import { useQuery } from '@tanstack/react-query';
import { useState } from 'react';
import { api } from '@/lib/api';

export type CompanionMessage = { id: string; role: string; content: string };

/** The last messages with this workspace's Companion, and sending one to it. */
export function useCompanionConversation({ workspaceId, sessionId, active, limit }: {
  workspaceId: string; sessionId: string | null | undefined; active: boolean; limit: number;
}) {
  const [text, setText] = useState('');
  const [sending, setSending] = useState<string | null>(null);
  const [error, setError] = useState('');
  const conversation = useQuery({
    queryKey: ['companion-messages', workspaceId, sessionId, limit],
    queryFn: () => api.get<{ messages: CompanionMessage[] }>(
      `/sessions/${encodeURIComponent(sessionId!)}/messages?roles=user,assistant&page=true&limit=${limit}`,
    ),
    enabled: active && !!sessionId,
    refetchInterval: active ? 15000 : false,
    retry: false,
  });

  async function send() {
    const message = text.trim();
    if (!sessionId || !message || sending !== null) return;
    setSending(message);
    setError('');
    try {
      await api.post('/chat', { sessionId, message, outputMode: 'inline' });
      setText(current => current.trim() === message ? '' : current);
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      void conversation.refetch();
      setSending(null);
    }
  }

  return { conversation, text, setText, sending, error, setError, send };
}
