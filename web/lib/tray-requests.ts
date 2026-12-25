'use client';

/**
 * Desktop: the tray menu lists what is waiting for you, and its answers come
 * back here (`web/src-tauri/src/companion.rs`). The main window stays loaded
 * while hidden, so it is the one that sends them.
 */
import { useQuery } from '@tanstack/react-query';
import { useRouter } from 'next/navigation';
import { useEffect, useRef } from 'react';
import type { CompanionGoalView } from '../../src/shared/companion-supervision';
import { api } from './api';
import { useGatewayStatus } from './gateway-context';
import { type Waiting, waitingApproval, waitingDecision, waitingPermission } from './pending-requests';
import { usePermissions } from './permission-context';
import { isDesktop } from './tauri-backend';
import { notifyDesktop, onTrayAnswer, updateTrayRequests } from './tauri-companion';
import { useWorkspace } from './workspace-context';
import { sessionHref } from './workspace-links';

/** Entries the menu lists; the rest are counted. */
const LISTED = 8;

export function useTrayRequests(signedIn: boolean): void {
  const desktop = isDesktop();
  const router = useRouter();
  const { permissions, approvals, approvePermission, denyPermission, approveApproval, denyApproval, approvalNotice } = usePermissions();
  const status = useGatewayStatus();
  const { activeWorkspace } = useWorkspace();
  const { data } = useQuery({
    queryKey: ['companion', activeWorkspace?.id],
    queryFn: () => api.get<{ goals: CompanionGoalView[] }>('/companion/goals'),
    enabled: desktop && signedIn && activeWorkspace?.kind === 'personal',
    refetchInterval: 30_000,
  });

  // Offline nothing can be answered; the list returns with the connection.
  const waiting: Waiting[] = signedIn && status !== 'disconnected' && status !== 'too_many_tabs' ? [
    ...permissions.map(waitingPermission),
    ...approvals.map(waitingApproval),
    ...(activeWorkspace?.kind === 'personal' ? data?.goals ?? [] : []).filter((goal) => goal.state === 'needs_decision').map(waitingDecision),
  ] : [];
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
      router.push(item?.goalId ? `/companion?goal=${item.goalId}`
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
