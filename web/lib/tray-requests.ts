'use client';

/**
 * Desktop: the tray menu lists what is waiting for you, and its answers come
 * back here (`web/src-tauri/src/companion.rs`). The main window stays loaded
 * while hidden, so it is the one that sends them.
 */
import { useQueryClient } from '@tanstack/react-query';
import { useRouter } from 'next/navigation';
import { useEffect, useRef } from 'react';
import { useGatewayStatus } from './gateway-context';
import { useNeedsYou } from './needs-you';
import { type Waiting, waitingApproval, waitingPermission, waitingThread } from './pending-requests';
import { usePermissions } from './permission-context';
import { isDesktop } from './tauri-backend';
import { notifyDesktop, onTrayAnswer, updateTrayRequests } from './tauri-companion';
import { inWorkspace, sessionHref } from './workspace-links';

/** Entries the menu lists; the rest are counted. */
const LISTED = 8;

export function useTrayRequests(signedIn: boolean): void {
  const desktop = isDesktop();
  const router = useRouter();
  const { permissions, approvals, approvePermission, denyPermission, approveApproval, denyApproval, approvalNotice } = usePermissions();
  const status = useGatewayStatus();
  // The window is hidden while the tray is used.
  const { data } = useNeedsYou(desktop && signedIn, true);
  // A request that came or was answered changes what needs you: read it again now.
  const queries = useQueryClient();
  const open = [...permissions, ...approvals].map((request) => request.requestId).join();
  useEffect(() => { void queries.invalidateQueries({ queryKey: ['needs-you'] }); }, [queries, open]);

  // Offline nothing can be answered; the list returns with the connection.
  const requests: Waiting[] = [...permissions.map(waitingPermission), ...approvals.map(waitingApproval)];
  const asked = new Set(requests.map((request) => request.sessionId));
  // A thread whose request is listed above is not listed again.
  const threads = (data?.items ?? []).filter((item) => !item.sessions.some((session) => asked.has(session.id)));
  const waiting: Waiting[] = signedIn && status !== 'disconnected' && status !== 'too_many_tabs'
    ? [...requests, ...threads.map(waitingThread)] : [];
  const listed = JSON.stringify({ requests: waiting.slice(0, LISTED), total: waiting.length });

  useEffect(() => {
    if (!desktop) return;
    const { requests, total } = JSON.parse(listed) as { requests: Waiting[]; total: number };
    void updateTrayRequests(requests, total).catch((err) => console.warn('tray request list failed to update', err));
  }, [desktop, listed]);

  const answeredAt = useRef(0);
  const answer = useRef<(id: string, action: string) => void>(() => {});
  // Kept current after each render, for the one listener below.
  useEffect(() => { answer.current = (id, action) => {
    const item = waiting.find((entry) => entry.id === id);
    if (action === 'open') {
      router.push(item?.goalId ? inWorkspace(`/companion?goal=${item.goalId}`, item.workspaceId)
        : item?.sessionId ? sessionHref(item.sessionId, item.workspaceId) : '/chat');
      return;
    }
    const allowed = action === 'approve' ? item?.canApprove : action === 'deny' && item?.canDeny;
    if (!item || !allowed) {
      void notifyDesktop('Octipus', 'That request is no longer waiting.').catch((err) => console.warn('notification failed', err));
      return;
    }
    answeredAt.current = Date.now();
    if (item.kind === 'permission') (action === 'approve' ? approvePermission : denyPermission)(id);
    else if (action === 'approve') approveApproval(id);
    else denyApproval(id);
  }; });

  // An answer the server refuses shows in the window, which may be hidden.
  useEffect(() => {
    if (!desktop || !approvalNotice || Date.now() - answeredAt.current > 30_000) return;
    answeredAt.current = 0;
    void notifyDesktop('Your answer was not taken', approvalNotice).catch((err) => console.warn('notification failed', err));
  }, [desktop, approvalNotice]);

  useEffect(() => {
    if (!desktop) return;
    let stop: (() => void) | undefined;
    let gone = false;
    void onTrayAnswer((id, action) => answer.current(id, action))
      .then((unlisten) => { if (gone) unlisten(); else stop = unlisten; })
      .catch((err) => console.warn('tray answers are not heard', err));
    return () => { gone = true; stop?.(); };
  }, [desktop]);
}
