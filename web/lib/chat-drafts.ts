/**
 * The text of messages not sent yet, kept on this device so it survives a
 * reload or a closed tab. Files are not kept. As with note drafts, browser
 * storage can be unavailable: then a draft lives as long as the page.
 */

const PREFIX = 'octipus.chat-draft';
/** A draft nobody came back to (its chat may be gone) is dropped after this. */
const KEEP_MS = 30 * 24 * 60 * 60 * 1000;

function draftKeys(): string[] {
  try {
    return Object.keys(localStorage).filter(key => key.startsWith(`${PREFIX}.`));
  } catch (err) {
    console.warn('Listing the saved chat drafts failed', err);
    return [];
  }
}

/** A user's saved drafts, by the key they were kept under. */
export function savedChatDrafts(userId: string): Array<[key: string, text: string]> {
  const mine = `${PREFIX}.${userId}.`;
  return draftKeys().filter(key => key.startsWith(mine)).flatMap(key => {
    try {
      const { text, savedAt } = JSON.parse(localStorage.getItem(key) ?? '{}') as { text?: unknown; savedAt?: unknown };
      if (typeof text === 'string' && typeof savedAt === 'number' && Date.now() - savedAt < KEEP_MS) return [[key.slice(mine.length), text] as [string, string]];
      localStorage.removeItem(key);
    } catch (err) {
      console.warn('Reading a saved chat draft failed', err);
    }
    return [];
  });
}

/** Keep a draft's text, or forget it when there is none. */
export function keepChatDraft(userId: string, key: string, text: string): void {
  const stored = `${PREFIX}.${userId}.${key}`;
  try {
    if (text) localStorage.setItem(stored, JSON.stringify({ text, savedAt: Date.now() }));
    else localStorage.removeItem(stored);
  } catch (err) {
    // Full or blocked storage: the composer still holds the text.
    console.warn('Keeping the chat draft on this device failed', err);
  }
}

/** Remove a user's drafts of a workspace that was deleted, also those another tab kept. */
export function dropChatDrafts(userId: string, workspaceId: string): void {
  for (const [key] of savedChatDrafts(userId)) if (isOfWorkspace(key, workspaceId)) keepChatDraft(userId, key, '');
}

/** The keys of what a chat keeps are JSON lists that begin with its workspace. */
export function isOfWorkspace(key: string, workspaceId: string): boolean {
  try {
    const parts: unknown = JSON.parse(key);
    return Array.isArray(parts) && parts[0] === workspaceId;
  } catch {
    return false; // Not such a key.
  }
}

/** Remove every chat draft kept in this browser (signing out). */
export function clearChatDrafts(): void {
  for (const key of draftKeys()) {
    try {
      localStorage.removeItem(key);
    } catch (err) {
      console.warn('Removing a saved chat draft failed', err);
    }
  }
}
