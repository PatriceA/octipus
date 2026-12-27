/**
 * `/find`: the messages of all the user's chats that contain every word of a
 * search, from `GET /sessions/search` (docs/CHAT-CONTINUITY.md).
 */
import type { FuzzyListItem } from '@/tui-kit/fuzzy-list';

interface SearchResponse {
  results: Array<{
    session: { id: string; title: string | null; updatedAt: string };
    count: number;
    messages: Array<{ id: string; role: string; createdAt: string; snippet: Array<{ text: string; match: boolean }> }>;
  }>;
  hasMore: boolean;
}

/** A message found, or a chat whose title alone matches (`messageId` absent). */
export interface Match { sessionId: string; title: string; messageId?: string; role?: string; at: string; text: string; count: number }

export async function findMessages(getJson: <T>(path: string) => Promise<T>, words: string): Promise<{ matches: Match[]; hasMore: boolean }> {
  const found = await getJson<SearchResponse>(`/sessions/search?${new URLSearchParams({ q: words })}`);
  if (!Array.isArray(found?.results)) throw new Error('the server sent no results');
  const matches = found.results.flatMap(({ session, count, messages }): Match[] => {
    const chat = { sessionId: session.id, title: session.title || '(untitled)', count };
    if (!messages.length) return [{ ...chat, at: session.updatedAt, text: '' }];
    return messages.map(message => ({ ...chat, messageId: message.id, role: message.role, at: message.createdAt, text: message.snippet.map(part => part.text).join('') }));
  });
  return { matches, hasMore: found.hasMore };
}

export function matchItems(matches: readonly Match[], current: string): FuzzyListItem<Match>[] {
  return matches.map(match => ({
    value: match,
    label: match.messageId ? `${match.role === 'user' ? '❯' : ' '} ${match.text}` : `# ${match.title}`,
    description: `${match.title}${match.sessionId === current ? ' (this session)' : ''} · ${match.at.slice(0, 10)}`,
    search: `${match.title} ${match.text}`,
  }));
}

export function matchPreview(match: Match): string {
  const more = match.count > 1 ? ` · ${match.count} messages here match` : '';
  return [match.title, `${match.at.slice(0, 16).replace('T', ' ')}${more}`, match.messageId ? 'Enter opens the chat at this message.' : 'Enter opens this chat.', '', match.text].join('\n');
}
