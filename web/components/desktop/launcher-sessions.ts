import { useQuery } from '@tanstack/react-query';
import type { SessionInfo } from '@/components/chat/session-list';
import { api } from '@/lib/api';

interface SessionResponse {
  sessions?: Array<SessionInfo & { context?: { previousCompanion?: boolean; devMode?: boolean; projectName?: string } }>;
  retentionDays?: number;
}

export const launcherSessionsKey = (workspaceId: string | null) => ['launcher-sessions', workspaceId] as const;

export function launcherSessionsQuery(workspaceId: string | null) {
  return {
    queryKey: launcherSessionsKey(workspaceId),
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      const data = await api.get<SessionResponse>('/sessions');
      return {
        retentionDays: data.retentionDays,
        sessions: (data.sessions ?? [])
          .filter(session => ['active', 'paused', 'failed', 'completed'].includes(session.status))
          .map(session => ({
            ...session,
            title: session.title || 'Untitled session',
            projectName: session.context?.projectName,
            devMode: session.context?.devMode,
            previousCompanion: session.context?.previousCompanion,
          })),
      };
    },
    staleTime: 5_000,
    retry: false,
  };
}

export function useLauncherSessions(workspaceId: string | null, enabled: boolean) {
  return useQuery({ ...launcherSessionsQuery(workspaceId), enabled: enabled && workspaceId !== null });
}
