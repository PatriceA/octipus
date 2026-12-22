'use client';

import { useQuery } from '@tanstack/react-query';
import { useMemo, useState } from 'react';
import { computeLineDiff } from '../../../src/shared/diff';
import type { SessionChangeDiff, SessionWorkProduct } from '../../../src/shared/session-changes';
import { api } from '@/lib/api';
import { useWorkspaceId } from '@/lib/workspace-context';
import DiffView from './diff-view';
import { productQueryKey, WorkProducts } from './work-products';

export default function ChangesTab({ sessionId }: { sessionId: string | null }) {
  const [expanded, setExpanded] = useState<string | null>(null);
  return <WorkProducts sessionId={sessionId} mode="changes" renderItem={item => {
    const open = expanded === item.path;
    return <>
      <button type="button" aria-expanded={open} title={item.path}
        onClick={() => setExpanded(open ? null : item.path)}
        className="flex w-full items-center gap-2 p-2 text-left text-sm hover:bg-surface-container-high">
        <span className="min-w-0 flex-1 break-all">{item.displayPath}</span>
        <span className="text-xs text-on-surface-variant">{item.status}</span>
      </button>
      {open && sessionId && <ProductDiff key={item.path} sessionId={sessionId} item={item} />}
    </>;
  }} />;
}

function ProductDiff({ sessionId, item }: { sessionId: string; item: SessionWorkProduct }) {
  const workspaceId = useWorkspaceId();
  const diff = useQuery({
    queryKey: [...productQueryKey(workspaceId, sessionId, 'changes'), 'diff', item.path],
    queryFn: () => api.get<SessionChangeDiff>(`/sessions/${encodeURIComponent(sessionId)}/changes/diff?${new URLSearchParams({
      view: 'session', path: item.path, evidence: item.evidenceId,
    })}`),
    retry: false,
  });
  const result = diff.data;
  const patch = useMemo(() => result && !result.binary && !result.truncated
    ? computeLineDiff(result.original, result.modified).patch : '', [result]);
  return <div className="space-y-2 border-t border-outline-variant/60 p-2 text-sm">
    {diff.isPending ? <p role="status">Loading diff…</p> : diff.isError ? <p role="alert" className="text-error">
      Could not load this diff. <button type="button" className="underline" onClick={() => void diff.refetch()}>Retry</button>
    </p> : result?.binary ? <p>Binary files have no text diff.</p> : result?.truncated ? <p>The file exceeds the text diff limit.</p>
      : patch ? <DiffView patch={patch} className="max-w-full overflow-x-auto text-xs" /> : <p>No text differences.</p>}
  </div>;
}
