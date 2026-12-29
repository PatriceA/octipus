import { api } from '@/lib/api';
import type { NewSessionOptions } from './new-session-dialog';

/** Create an empty chat. Only an explicit development choice attaches project context. */
export function createSession(opts: NewSessionOptions) {
  const title = opts.devMode ? `Dev: ${opts.projectName || 'project'}` : 'New Chat';
  return api.post<{ id: string; title: string; updatedAt: string }>('/sessions', {
    channelType: 'webchat',
    channelId: `chat-${Date.now().toString(36)}`,
    title,
    context: opts.devMode
      ? { devMode: true, projectPath: opts.projectPath, projectName: opts.projectName }
      : {},
  }).then(result => ({ ...result, title: result.title || title }));
}
