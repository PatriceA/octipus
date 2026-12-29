import { useQuery, useQueryClient } from '@tanstack/react-query';
import { useState } from 'react';
import { deliveryActivity, updateActivity } from '@/components/chat/activity-state';
import type { SessionActivity } from '@/components/chat/activity-strip';
import { SessionList, type SessionInfo, type SessionLifecycle, type SessionListStatus } from '@/components/chat/session-list';
import { SessionMatches } from '@/components/chat/session-matches';
import { SessionPullRequests, type SessionPullRequest } from '@/components/chat/session-pull-requests';
import { useGatewayMessages, useGatewayStatus } from '@/lib/gateway-context';
import { api } from '@/lib/api';
import { usePermissions } from '@/lib/permission-context';
import { workspaceDeskSchema, workspaceRunsSchema } from '../../../src/shared/workspace-desk';
import { launcherSessionsKey } from './launcher-sessions';

export function LauncherSessionBrowser({
  workspaceId, personal, sessions, retentionDays, canWrite, activeSessionId, onSelect, onCreate, onDeleted,
}: {
  workspaceId: string;
  personal: boolean;
  sessions: SessionInfo[];
  retentionDays?: number;
  canWrite: boolean;
  activeSessionId: string | null;
  /** `messageId`: open the conversation at that message. */
  onSelect: (id: string, messageId?: string) => void;
  onCreate: () => void;
  onDeleted: (id: string) => void;
}) {
  const client = useQueryClient();
  const { permissions, approvals } = usePermissions();
  const [error, setError] = useState('');
  const [activityBySession, setActivityBySession] = useState<Record<string, SessionActivity>>({});
  const connected = useGatewayStatus() === 'connected';
  useGatewayMessages(message => {
    if (message.type !== 'event' && message.type !== 'chat.delivery') return;
    const id = message.type === 'event' ? message.event.sessionId : message.sessionId;
    if (!id || !sessions.some(session => session.id === id)) return;
    setActivityBySession(previous => {
      const current = previous[id];
      const next = message.type === 'event' ? updateActivity(current, message.event) : deliveryActivity(current, message);
      if (next === current) return previous;
      const updated = { ...previous };
      if (next) updated[id] = next;
      else delete updated[id];
      return updated;
    });
  });
  const liveWork = useQuery({
    queryKey: ['workspace-live-work', workspaceId],
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return workspaceRunsSchema.parse(await api.get('/sessions/desk?view=live', { retryRateLimit: false }));
    },
    staleTime: 5_000,
    retry: false,
  });
  const savedWork = useQuery({
    queryKey: ['workspace-desk', workspaceId],
    enabled: personal,
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return workspaceDeskSchema.parse(await api.get('/sessions/desk', { retryRateLimit: false }));
    },
    staleTime: 90_000,
    retry: false,
  });
  const pullRequestsKey = ['launcher-pull-requests', workspaceId];
  const linked = useQuery({
    queryKey: pullRequestsKey,
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return api.get<{ pullRequests?: SessionPullRequest[] }>('/sessions/pull-requests');
    },
    staleTime: 30_000,
    refetchInterval: 60_000,
    retry: false,
  });
  const pullRequests = new Map<string, SessionPullRequest[]>();
  for (const link of linked.data?.pullRequests ?? []) pullRequests.set(link.sessionId, [...(pullRequests.get(link.sessionId) ?? []), link]);
  const [shownId, setShownId] = useState<string | null>(null);
  const shown = sessions.find(session => session.id === shownId);
  const requests = new Set([...permissions, ...approvals].map(request => request.sessionId));
  const live = new Map((liveWork.data?.sessions ?? []).map(session => [session.id, session]));
  const saved = new Map((savedWork.data?.sessions ?? []).map(session => [session.id, session.state]));
  const statuses = new Map<string, SessionListStatus>();
  for (const session of sessions) {
    const run = live.get(session.id);
    const state = saved.get(session.id);
    const activity = connected ? activityBySession[session.id] : undefined;
    if (requests.has(session.id) || run?.needsInput || state === 'needs_you') statuses.set(session.id, 'needsYou');
    else if (activity?.waits && Object.keys(activity.waits).length) statuses.set(session.id, 'blocked');
    else if (run?.queued || activity?.status === 'queued') statuses.set(session.id, 'queued');
    else if (run?.running || run?.pipeline?.status === 'running' || activity?.status === 'working') statuses.set(session.id, 'working');
    else if (run?.pipeline?.status === 'paused' || session.status === 'paused' || state === 'paused') statuses.set(session.id, 'paused');
    else if (session.status === 'failed' || run?.pipeline?.status === 'failed' || activity?.status === 'failed') statuses.set(session.id, 'failed');
    else if (state === 'blocked') statuses.set(session.id, 'blocked');
  }

  async function change(id: string, patch?: { title: string } | { pinned: boolean } | SessionLifecycle) {
    if (api.getWorkspaceId() !== workspaceId) return;
    try {
      setError('');
      const path = `/sessions/${encodeURIComponent(id)}`;
      if (patch) await api.patch(path, patch);
      else {
        await api.delete(path);
        if (api.getWorkspaceId() === workspaceId) onDeleted(id);
      }
      await client.invalidateQueries({ queryKey: launcherSessionsKey(workspaceId) });
      // Setting aside or deleting changes what needs you.
      await client.invalidateQueries({ queryKey: ['needs-you'] });
    } catch (problem) {
      setError(problem instanceof Error ? problem.message : 'Could not update the session.');
    }
  }

  return <>
    {error && <p role="alert" className="px-3 py-2 text-sm text-error">{error}</p>}
    {linked.isError && <p role="alert" className="px-3 py-2 text-sm text-error">Could not load the pull requests of your sessions.</p>}
    <SessionList sessions={sessions} activeSessionId={activeSessionId} statuses={statuses} retentionDays={retentionDays} onSelect={onSelect}
      matches={(query, listed) => <SessionMatches workspaceId={workspaceId} query={query} listed={listed} onOpen={onSelect} />}
      onCreate={canWrite ? onCreate : undefined}
      onRename={canWrite ? (id, title) => { void change(id, { title }); } : undefined}
      onTogglePin={canWrite ? (id, pinned) => { void change(id, { pinned }); } : undefined}
      onLifecycle={canWrite ? (id, lifecycle) => { void change(id, lifecycle); } : undefined}
      onDelete={canWrite ? id => { void change(id); } : undefined}
      pullRequests={pullRequests} onPullRequests={setShownId} />
    {shown && <SessionPullRequests sessionId={shown.id} title={shown.title} kept={!!shown.pinned} canWrite={canWrite} onClose={() => setShownId(null)}
      onChanged={() => {
        // A check may have found a merge, which settles the session.
        void client.invalidateQueries({ queryKey: pullRequestsKey });
        void client.invalidateQueries({ queryKey: launcherSessionsKey(workspaceId) });
        void client.invalidateQueries({ queryKey: ['needs-you'] });
      }} />}
  </>;
}
