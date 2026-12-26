/**
 * What needs you, in every personal workspace: the one list behind Today, the
 * bell and the tray. The server groups it as the project home does.
 */
import { useQuery } from '@tanstack/react-query';
import { type NeedsYouItem, needsYouSchema } from '../../src/shared/companion-threads';
import { api } from './api';
import { inWorkspace, sessionHref } from './workspace-links';

export function useNeedsYou(enabled = true, inBackground = false) {
  return useQuery({
    queryKey: ['needs-you'],
    queryFn: async () => needsYouSchema.parse(await api.get('/me/needs-you')),
    enabled,
    refetchInterval: 30_000,
    refetchIntervalInBackground: inBackground,
  });
}

/** Where an item is answered: its session, or the page of the goal or thread that itself waits. */
export function needsYouHref(item: NeedsYouItem): string {
  return item.sessionId
    ? sessionHref(item.sessionId, item.workspaceId)
    : inWorkspace(`/companion?goal=${encodeURIComponent(item.id)}`, item.workspaceId);
}
