'use client';

import { useIsMutating, useMutation, useQueryClient } from '@tanstack/react-query';
import { useState } from 'react';
import { launcherSessionsKey } from '@/components/desktop/launcher-sessions';
import type { CompanionChatSettings } from '@/hooks/useCompanionChat';
import { api } from '@/lib/api';
import type { SessionInfo } from './session-list';

export function useRestarting(sessionId?: string | null) {
  return useIsMutating({ mutationKey: ['restart-chat', sessionId] }) > 0;
}

type Props = {
  sessionId: string;
  workspaceId: string;
  companion: boolean;
  protectedChat: boolean;
  busy: boolean;
  onStarted?: (session: SessionInfo, deleted: boolean) => void;
};

/** Keyed by the source chat. Consent to delete never follows a session switch. */
export function FreshConversation(props: Props) {
  return <Fresh key={props.sessionId} {...props} />;
}

function Fresh({ sessionId, workspaceId, companion, protectedChat, busy, onStarted }: Props) {
  const cache = useQueryClient();
  const [confirm, setConfirm] = useState(false);
  const settings = ['companion-settings', workspaceId];
  const restart = useMutation({
    mutationKey: ['restart-chat', sessionId],
    mutationFn: async (deletePrevious: boolean) => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The workspace changed. Reopen this chat.');
      const result = await api.post<SessionInfo>(`/sessions/${encodeURIComponent(sessionId)}/restart`, { companion, deletePrevious });
      if (!result?.id || result.id === sessionId) throw new Error('Could not confirm the new chat. Refresh before trying again.');
      return result;
    },
    onSuccess: async (created, deleted) => {
      if (companion) {
        await cache.cancelQueries({ queryKey: settings });
        cache.setQueryData<CompanionChatSettings>(settings, old => old?.supervisorSessionId === sessionId
          ? { ...old, supervisorSessionId: created.id } : old);
      }
      if (deleted) cache.removeQueries({ queryKey: ['companion-messages', workspaceId, sessionId] });
      if (api.getWorkspaceId() !== workspaceId) return;
      onStarted?.(created, deleted);
      void cache.invalidateQueries({ queryKey: launcherSessionsKey(workspaceId) });
      if (companion) void cache.invalidateQueries({ queryKey: settings });
    },
    onError: () => {
      if (companion && api.getWorkspaceId() === workspaceId) void cache.invalidateQueries({ queryKey: settings });
    },
  });
  const disabled = busy || restart.isPending;
  return <div className={protectedChat ? 'mx-auto my-1 max-w-3xl rounded-xl bg-surface-container p-3 text-sm' : 'text-sm'}>
    {protectedChat && <p><strong>Protected conversation.</strong> No local model available? Start fresh and leave sensitive details out of the new chat.</p>}
    {confirm ? <div className="space-y-2" role="group" aria-label="Delete previous conversation">
      <p>Delete this entire session, including its messages and run history? This cannot be undone. Workspace files stay in place.</p>
      <div className="flex flex-wrap gap-3">
        <button type="button" className="font-semibold text-error underline" disabled={disabled} onClick={() => restart.mutate(true)}>Delete chat and start fresh</button>
        <button type="button" className="underline" disabled={disabled} onClick={() => setConfirm(false)}>Cancel</button>
      </div>
    </div> : <>
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
        <button type="button" className="min-h-9 font-semibold text-primary underline disabled:opacity-50" disabled={disabled}
          onClick={() => restart.mutate(false)}>{companion ? 'New request' : 'Start fresh'}</button>
        {protectedChat && <button type="button" className="min-h-9 underline" disabled={disabled} onClick={() => setConfirm(true)}>Delete this chat…</button>}
      </div>
      <p className="text-xs text-on-surface-variant">{companion ? 'Starts a fresh Companion chat with the same model and tools.' : 'Starts an empty chat.'} This conversation stays in Sessions.</p>
    </>}
    {restart.isPending && <p role="status">Starting a fresh chat…</p>}
    {restart.isError && <p role="alert" className="text-error">{restart.error.message}</p>}
  </div>;
}
