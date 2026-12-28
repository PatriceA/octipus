import { createContext, useCallback, useContext, useEffect, useState, useSyncExternalStore, type ReactNode, type SetStateAction } from 'react';
import { dropChatDrafts, isOfWorkspace, keepChatDraft, savedChatDrafts } from '@/lib/chat-drafts';
import { useWorkspaceId } from '@/lib/workspace-context';

/** The composer's text and unsaved workspace setup: kept on this device too, so they survive a reload. */
const DRAFT_FIELDS: readonly unknown[] = ['text', 'workspace-setup'];

const valueKey = (workspaceId: string | null, sessionId: string | null, field: string) => JSON.stringify([workspaceId, sessionId, field]);
const isDraft = (key: string) => DRAFT_FIELDS.includes((JSON.parse(key) as unknown[])[2]);

function createChatMemory(userId?: string) {
  const values = new Map<string, unknown>(userId ? savedChatDrafts(userId) : []);
  const listeners = new Set<() => void>();
  const previewUrls = new Set<string>();
  return {
    read: <T,>(key: string, initial: T) => values.has(key) ? values.get(key) as T : initial,
    write: <T,>(key: string, initial: T, action: SetStateAction<T>) => {
      const current = values.has(key) ? values.get(key) as T : initial;
      const next = typeof action === 'function' ? (action as (value: T) => T)(current) : action;
      if (Object.is(current, next)) return;
      if (Object.is(initial, next)) values.delete(key);
      else values.set(key, next);
      if (userId && typeof next === 'string' && isDraft(key)) keepChatDraft(userId, key, next);
      listeners.forEach(notify => notify());
    },
    /** Drops what was kept for a workspace that was deleted. */
    forget: (workspaceId: string) => {
      for (const key of [...values.keys()]) if (isOfWorkspace(key, workspaceId)) values.delete(key);
      if (userId) dropChatDrafts(userId, workspaceId);
      listeners.forEach(notify => notify());
    },
    subscribe: (notify: () => void) => {
      listeners.add(notify);
      return () => { listeners.delete(notify); };
    },
    previewUrls,
  };
}

const ChatMemory = createContext<ReturnType<typeof createChatMemory> | null>(null);

/** One signed-in user's in-tab drafts, including files, survive route changes; the text also a reload. */
export function ChatMemoryProvider({ userId, children }: { userId?: string; children: ReactNode }) {
  const [memory] = useState(() => createChatMemory(userId));
  useEffect(() => {
    const urls = memory.previewUrls;
    return () => {
      for (const url of urls) URL.revokeObjectURL(url);
      urls.clear();
    };
  }, [memory]);
  return <ChatMemory.Provider value={memory}>{children}</ChatMemory.Provider>;
}

export function useChatMemory() {
  const memory = useContext(ChatMemory);
  if (!memory) throw new Error('Chat memory is unavailable');
  return memory;
}

export function useSessionValue<T>(field: string, sessionId: string | null, initial: T) {
  const memory = useChatMemory();
  const workspaceId = useWorkspaceId();
  const key = valueKey(workspaceId, sessionId, field);
  const value = useSyncExternalStore(memory.subscribe, () => memory.read(key, initial));
  const update = useCallback((action: SetStateAction<T>) => memory.write(key, initial, action), [memory, key, initial]);
  return [value, update] as const;
}
