'use client';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ChevronDown, Loader2, Trash2, X } from 'lucide-react';
import { useState } from 'react';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { useWorkspace, useWorkspaceId } from '@/lib/workspace-context';

interface MemoryRow {
  id: string;
  factType: string;
  agentScope: string | null;
  /** Null: known in every workspace. Left out by an older server. */
  workspaceId?: string | null;
  content: string;
  confidence: number;
  supersededBy: string | null;
  validUntil: string | null;
  /** The owner's own words this was learned from; null on older rows. */
  sourceQuote: string | null;
  kind: string | null;
  status: string | null;
  expiresAt: string | null;
  archiveReason: string | null;
  accessCount: number;
  lastAccessedAt: string | null;
  createdAt: string;
  updatedAt: string;
}

interface MemoryListResponse {
  memories: MemoryRow[];
  total: number;
  includeHistory: boolean;
}

const FACT_TYPES = ['preference', 'profile', 'relationship', 'skill_observation', 'workflow_note'] as const;

export default function MemoryPage() {
  const workspaceId = useWorkspaceId();
  const { workspaces } = useWorkspace();
  const qc = useQueryClient();
  const where = (id: string | null) => id === null ? 'All workspaces' : id === workspaceId ? 'This workspace' : `Only in ${workspaces.find(own => own.id === id)?.name ?? 'another workspace'}`;
  const [includeHistory, setIncludeHistory] = useState(false);
  const [factType, setFactType] = useState<string>('');
  const [expandedId, setExpandedId] = useState<string | null>(null);

  const list = useQuery<MemoryListResponse>({
    queryKey: ['memory', { includeHistory, factType }, workspaceId],
    queryFn: () => {
      const params = new URLSearchParams();
      if (includeHistory) params.set('includeHistory', 'true');
      if (factType) params.set('factType', factType);
      const qs = params.toString();
      return api.get<MemoryListResponse>(`/memory${qs ? `?${qs}` : ''}`);
    },
  });

  const del = useMutation({
    mutationFn: (id: string) => api.delete(`/memory/${id}`),
    onSuccess: () => qc.invalidateQueries({ queryKey: ['memory'] }),
  });

  const chain = useQuery({
    queryKey: ['memory-chain', expandedId, workspaceId],
    queryFn: () => expandedId ? api.get<{ chain: MemoryRow[] }>(`/memory/${expandedId}/chain`) : null,
    enabled: !!expandedId,
  });

  return (
    <div className="max-w-3xl mx-auto">
      <PageHeader
        title="memory"
        description="Review what Octipus learned from your messages. Deleting a memory keeps its history for auditing."
      />

      <div className="flex flex-wrap gap-3 items-center mb-4 text-sm">
        <label className="flex items-center gap-2">
          <input
            type="checkbox"
            checked={includeHistory}
            onChange={(e) => setIncludeHistory(e.target.checked)}
          />
          Show superseded rows
        </label>
        <select
          aria-label="Fact type"
          value={factType}
          onChange={(e) => setFactType(e.target.value)}
          className="rounded-lg border border-outline-variant bg-surface-container px-3 py-2 text-sm"
        >
          <option value="">All fact types</option>
          {FACT_TYPES.map((t) => (
            <option key={t} value={t}>
              {t.replaceAll('_', ' ')}
            </option>
          ))}
        </select>
        {list.isFetching && <Loader2 className="w-4 h-4 animate-spin" />}
      </div>

      {list.error && (
        <div className="border border-error/40 bg-error-container/40 text-error p-3 rounded-xs mb-4 text-sm">
          Failed to load memories: {(list.error as Error).message}
        </div>
      )}

      {list.data && list.data.memories.length === 0 && (
        <p className="rounded-2xl bg-surface-container p-6 text-center text-sm text-on-surface-variant">
          {factType ? 'No memories of this type.' : 'No memories yet. Ask Octipus to remember something in a conversation.'}
        </p>
      )}

      <ul className="space-y-2 stagger">
        {list.data?.memories.map((m) => {
          const isExpired = (m.validUntil && new Date(m.validUntil) < new Date())
            || (m.expiresAt && new Date(m.expiresAt) < new Date());
          const isSuperseded = !!m.supersededBy;
          const inactive = isExpired || isSuperseded;
          return (
            <li
              key={m.id}
              className={`border border-outline-variant/60 bg-surface-container rounded-2xl p-4 wrap-anywhere ${inactive ? 'opacity-50' : ''}`}
            >
              <div className="flex justify-between items-start gap-3">
                <div className="flex-1 min-w-0">
                  <div className="flex flex-wrap items-center gap-2 text-xs text-on-surface-variant mb-2">
                    <span className="bg-surface-container-high px-2 py-1 rounded-full capitalize">{m.factType.replaceAll('_', ' ')}</span>
                    {m.workspaceId !== undefined && <span className="border border-outline-variant px-2 py-0.5 rounded-full"
                      title={m.workspaceId === null ? 'Used in every workspace' : 'Used only in this one workspace'}>{where(m.workspaceId)}</span>}
                    {m.status === 'tentative' && <span title="Said once">Tentative</span>}
                    {isSuperseded && <span className="border border-warning/60 px-1.5 rounded-xs text-warning">superseded</span>}
                    {isExpired && (
                      <span className="border border-error/60 px-1.5 rounded-xs text-error">
                        {m.archiveReason && m.archiveReason !== 'expired' ? m.archiveReason : 'expired'}
                      </span>
                    )}
                    {!isExpired && m.expiresAt && (
                      <span className="opacity-50">until {new Date(m.expiresAt).toLocaleDateString()}</span>
                    )}
                  </div>
                  <div className="text-sm">{m.content}</div>
                  {expandedId === m.id && (
                    <p className="mt-2 text-xs text-on-surface-variant">
                      {m.kind && `${m.kind} · `}{m.agentScope && `Scope ${m.agentScope} · `}
                      {m.confidence < 0.9 && `Confidence ${m.confidence.toFixed(2)} · `}
                      {m.accessCount} reads · {new Date(m.updatedAt).toLocaleDateString()}
                    </p>
                  )}
                  {expandedId === m.id && m.sourceQuote && (
                    <blockquote
                      className="mt-1 border-l-2 border-foreground/20 pl-2 text-xs italic opacity-70"
                      title="Your own words this memory was learned from"
                    >
                      “{m.sourceQuote}”
                    </blockquote>
                  )}
                </div>
                <div className="flex gap-1 shrink-0">
                  <button
                    type="button"
                    onClick={() => setExpandedId(expandedId === m.id ? null : m.id)}
                    className="p-2 hover:bg-surface-container-high rounded-lg"
                    aria-expanded={expandedId === m.id}
                    title="Source and history"
                  >
                    <ChevronDown
                      className={`w-4 h-4 transition-transform ${expandedId === m.id ? 'rotate-180' : ''}`}
                    />
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      if (confirm('Delete this memory? It stays in the audit log.')) {
                        del.mutate(m.id);
                      }
                    }}
                    disabled={inactive || del.isPending}
                    className="p-2 hover:bg-surface-container-high rounded-lg disabled:opacity-30"
                    title={inactive ? 'Already inactive' : 'Delete'}
                  >
                    <Trash2 className="w-4 h-4" />
                  </button>
                </div>
              </div>

              {del.error && del.variables === m.id && (
                <div role="alert" className="mt-3 flex items-center justify-between gap-2 rounded-lg bg-error-container p-3 text-sm text-on-error-container">
                  Delete failed: {del.error.message}
                  <button type="button" aria-label="Dismiss error" onClick={() => del.reset()}><X className="size-4" /></button>
                </div>
              )}
              {expandedId === m.id && chain.isLoading && <Loader2 className="size-4 animate-spin" />}
              {expandedId === m.id && chain.error && <p role="alert" className="text-sm text-error">{chain.error.message}</p>}
              {expandedId === m.id && chain.data && (
                <div className="mt-3 pl-4 border-l-2 border-foreground/20 text-xs space-y-1">
                  <div className="section-label">History · oldest first</div>
                  {chain.data.chain.slice().reverse().map((row, i) => (
                    <div key={row.id} className="flex gap-2">
                      <span className="opacity-50 font-mono">v{i + 1}</span>
                      <span className="font-mono opacity-70">{new Date(row.createdAt).toLocaleDateString()}</span>
                      <span>{row.content}</span>
                    </div>
                  ))}
                </div>
              )}
            </li>
          );
        })}
      </ul>
    </div>
  );
}
