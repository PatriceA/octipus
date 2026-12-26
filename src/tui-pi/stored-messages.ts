/**
 * The chat's messages as the server stores them, for `/edit`, `/retry` and
 * `/branch`: those name a message by its stored id, which the transcript does
 * not know of an answer that arrived live or of what another client sent.
 */
import type { FuzzyListItem } from '@/tui-kit/fuzzy-list';
import { inlineUiFallbackText } from '../shared/inline-ui/fence';
import { userMessageView } from '../shared/user-attachments';

export interface StoredMessage {
  id: string;
  role: 'user' | 'assistant';
  content: string;
  at: string;
  /** Paths of the files the user sent with it. */
  files: string[];
  /** The user's own words, which another message can take the place of: no command, view answer or wake-up. */
  replaceable: boolean;
}

/** One page of `GET /sessions/:id/messages?page=true`, the fields read here. */
interface StoredPage {
  messages: Array<{ id: string; role: string; content: string; createdAt: string; metadata?: { trigger?: string; attachments?: unknown; inlineUiAction?: unknown } | null }>;
}

/** Messages offered: the newest, one page of the route. */
export const OFFERED = 100;

/** The newest messages of a session, oldest first. */
export async function storedMessages(getJson: <T>(path: string) => Promise<T>, sessionId: string): Promise<StoredMessage[]> {
  const query = new URLSearchParams({ page: 'true', limit: String(OFFERED), roles: 'user,assistant', aggregate: 'false' });
  const page = await getJson<StoredPage>(`/sessions/${encodeURIComponent(sessionId)}/messages?${query}`);
  if (!Array.isArray(page?.messages)) throw new Error('the server sent no messages');
  return page.messages.flatMap(({ id, role, content, createdAt: at, metadata }): StoredMessage[] => {
    if (role === 'assistant') return content.trim() ? [{ id, role, content: inlineUiFallbackText(content), at, files: [], replaceable: false }] : [];
    if (role !== 'user') return [];
    const view = userMessageView(content, metadata?.attachments);
    return [{
      id, role, content: view.content, at, files: view.attachments?.map(file => file.path) ?? [],
      replaceable: (metadata?.trigger ?? 'user') === 'user' && !metadata?.inlineUiAction && !view.content.startsWith('/'),
    }];
  });
}

/**
 * The question `/retry` answers anew: the last one, when only its answer (or
 * nothing) follows. Anything else after it, such as a reminder, would leave
 * the chat with it.
 */
export function questionToRetry(messages: readonly StoredMessage[]): StoredMessage | undefined {
  const at = messages.findLastIndex(message => message.role === 'user');
  const question = messages[at];
  return question?.replaceable && messages.length - at <= 2 ? question : undefined;
}

/** Newest first, as the pickers list them. */
export function storedItems(messages: readonly StoredMessage[]): FuzzyListItem<StoredMessage>[] {
  return messages.map(message => ({
    value: message,
    label: `${message.role === 'user' ? '❯' : ' '} ${firstLine(message)}`,
    description: message.at.slice(0, 16).replace('T', ' '),
    search: message.content,
  })).reverse();
}

const firstLine = (message: StoredMessage): string => message.content.split('\n').find(line => line.trim())?.trim() ?? '';

export function storedPreview(message: StoredMessage, enter: string): string {
  return [enter, ...(message.files.length ? [`With ${message.files.length} file${message.files.length === 1 ? '' : 's'}`] : []), '', message.content].join('\n');
}
