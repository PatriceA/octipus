'use client';

/**
 * The line a conversation shows when a turn changed something about the
 * assistant itself (`/sessions/{id}/self-changes`), with View and Undo.
 */

import { useQuery, useQueryClient } from '@tanstack/react-query';
import Link from 'next/link';
import { useState } from 'react';
import { api } from '@/lib/api';

export interface SelfChange {
  id: string;
  kind: string;
  summary: string;
  createdAt: string;
  undone: boolean;
}

export const selfChangesKey = (sessionId: string | null) => ['self-changes', sessionId] as const;

/**
 * The session's changes. Read again every 20 seconds as well as after a turn:
 * memory is learned after the answer is already out.
 */
export function useSelfChanges(sessionId: string | null): SelfChange[] | undefined {
  return useQuery({
    queryKey: selfChangesKey(sessionId),
    queryFn: async () => (await api.get<{ changes: SelfChange[] }>(`/sessions/${sessionId}/self-changes`)).changes,
    enabled: !!sessionId,
    refetchInterval: 20_000,
    retry: false,
  }).data;
}

function viewHref(kind: string): string {
  if (kind.startsWith('memory_')) return '/memory';
  if (kind.startsWith('instruction_')) return '/companion';
  return kind === 'persona' ? '/persona' : '/skills';
}

export function SelfChangeLine({ change, sessionId }: { change: SelfChange; sessionId: string }) {
  const cache = useQueryClient();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const undo = () => {
    setBusy(true);
    setError(null);
    void api.post(`/sessions/${sessionId}/self-changes/${change.id}/undo`, {})
      .then(() => cache.invalidateQueries({ queryKey: selfChangesKey(sessionId) }))
      .catch(reason => setError(reason instanceof Error ? reason.message : String(reason)))
      .finally(() => setBusy(false));
  };
  return (
    <div className="flex flex-wrap items-baseline justify-center gap-x-2 px-4 py-1 text-[11px] text-on-surface-variant" data-testid="self-change">
      <span className={change.undone ? 'line-through break-words' : 'break-words'}>{change.summary}</span>
      <Link href={viewHref(change.kind)} className="underline hover:text-on-surface">View</Link>
      {change.undone ? <span>Undone</span>
        : <button type="button" className="underline hover:text-on-surface disabled:opacity-50" disabled={busy} onClick={undo}>Undo</button>}
      {error && <span role="alert" className="text-error">{error}</span>}
    </div>
  );
}
