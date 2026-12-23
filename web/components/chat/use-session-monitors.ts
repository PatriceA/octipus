import { useQuery } from '@tanstack/react-query';
import { useEffect, useRef } from 'react';
import { api } from '@/lib/api';
import { useWorkspaceId } from '@/lib/workspace-context';

type Monitor = {
  id: string; name: string; status: string; source: { kind: string; usageLimit?: { model: string } }; deadline: string;
  lastCheckedAt: string | null; nextCheckAt: string; lastError: string | null;
};

const wakePending = (row: Monitor) => ['armed', 'ready', 'delivering'].includes(row.status);
const checkTime = (row: Monitor) => Math.min(Date.parse(row.nextCheckAt), Date.parse(row.deadline));

export function monitorSummary(rows: Monitor[], failed: boolean, now: number) {
  const pending = rows.filter(wakePending);
  if (!pending.length) return null;
  if (failed) return { label: 'Monitor status unavailable', detail: '' };
  const count = pending.length === 1 ? '1 monitor' : `${pending.length} monitors`;
  if (pending.some(row => row.status === 'delivering')) return { label: `${count} · Resuming session`, detail: '' };
  if (pending.some(row => row.status === 'ready')) return { label: `${count} · Wake-up queued`, detail: '' };
  if (pending.every(row => row.source.usageLimit)) {
    const at = new Date(Math.min(...pending.map(checkTime)));
    const today = at.toDateString() === new Date(now).toDateString();
    return {
      label: 'Waiting for the usage limit to reset',
      detail: `Continues at ${at.toLocaleString(undefined, { dateStyle: today ? undefined : 'medium', timeStyle: 'short' })}`,
    };
  }
  const next = Math.min(...pending.map(checkTime));
  const label = `${count} · Waiting for wake-up`;
  if (!Number.isFinite(next)) return { label, detail: '' };
  if (next <= now) return { label, detail: 'Check due' };
  const date = new Date(next);
  const today = date.toDateString() === new Date(now).toDateString();
  const time = date.toLocaleString(undefined, { dateStyle: today ? undefined : 'medium', timeStyle: 'medium' });
  return { label, detail: `Next check ${time}` };
}

export function useSessionMonitors(sessionId: string, {
  enabled = true, running = false, panel = false,
}: { enabled?: boolean; running?: boolean; panel?: boolean }) {
  const workspaceId = useWorkspaceId();
  const query = useQuery({
    queryKey: ['session-monitors', workspaceId, sessionId],
    enabled,
    queryFn: async () => {
      const result = await api.get<{ monitors: Monitor[] }>(`/sessions/${encodeURIComponent(sessionId)}/monitors`);
      if (!Array.isArray(result?.monitors)) throw new Error('Invalid session monitor response');
      return result.monitors;
    },
    retry: false,
    refetchInterval: query => panel || running || query.state.data?.some(wakePending) ? 5_000 : 30_000,
  });
  const { refetch } = query;
  const wasRunning = useRef(running);
  useEffect(() => {
    // A turn can arm a monitor and finish between two polls.
    if (enabled && wasRunning.current && !running) void refetch();
    wasRunning.current = running;
  }, [enabled, refetch, running]);
  return query;
}
