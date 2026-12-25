import { useQuery } from '@tanstack/react-query';
import { useCallback, useEffect, useRef } from 'react';
import { workspaceOverviewSchema } from '../../src/shared/workspace-overview';
import type { GatewayEventType } from '../../src/shared/gateway-protocol';
import { api } from '@/lib/api';
import { useGatewayMessages } from '@/lib/gateway-context';
import { useAuth } from '@/lib/auth-context';
import { useWorkspace } from '@/lib/workspace-context';

/** What can move a thread into or out of `needs you` and `working`. */
const CHANGES = new Set<GatewayEventType>([
  'agent.spawned', 'agent.completed', 'agent.stopped', 'session.stopped', 'chat.response', 'chat.error',
  'permission.request', 'permission.resolved', 'agent.approval_required', 'approval.resolved', 'pipeline.event',
]);
/** A burst of events reads the overview once in this time. */
const SETTLE_MS = 2_000;
/** For what no event tells, such as work in another process. */
const SLOW_MS = 60_000;

/** What waits and works in every workspace the user may open. */
export function useWorkspaceOverview(enabled: boolean) {
  const { activeWorkspace } = useWorkspace();
  const userId = useAuth().user?.id;
  const active = activeWorkspace?.id ?? null;
  const overview = useQuery({
    // Read again after a switch, which empties the cache.
    queryKey: ['workspace-overview', userId, active],
    queryFn: async () => workspaceOverviewSchema.parse(await api.get('/me/workspaces/overview', { retryRateLimit: false })),
    enabled: enabled && active !== null,
    // Of the workspace left behind, never of another account.
    placeholderData: (previous, query) => query?.queryKey[1] === userId ? previous : undefined,
    refetchInterval: SLOW_MS,
    retry: false,
  });
  const { refetch } = overview;

  const timer = useRef<number | null>(null);
  useEffect(() => () => {
    if (timer.current !== null) window.clearTimeout(timer.current);
    timer.current = null;
  }, []);
  useGatewayMessages(message => {
    if (!enabled || active === null || timer.current !== null) return;
    if (message.type !== 'permission.pending' && !(message.type === 'replay' && message.gap)
      && !(message.type === 'event' && CHANGES.has(message.event.type))) return;
    timer.current = window.setTimeout(() => {
      timer.current = null;
      void refetch();
    }, SETTLE_MS);
  });

  const refresh = useCallback(() => { void refetch(); }, [refetch]);
  return { ...overview, refresh };
}
