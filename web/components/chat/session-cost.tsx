'use client';
import { useQuery } from '@tanstack/react-query';
import { api } from '@/lib/api';
import { useWorkspaceId } from '@/lib/workspace-context';

interface Stats {
  totalCost: number;
  reportedCost?: number;
  estimatedCost?: number;
  unknownCostRequests?: number;
  unknownUsageRequests?: number;
  requestCount: number;
  totalInputTokens: number;
  totalOutputTokens: number;
  cacheReadTokens?: number;
  cacheCreationTokens?: number;
}

const tokens = new Intl.NumberFormat();
const usd = new Intl.NumberFormat(undefined, { style: 'currency', currency: 'USD', maximumFractionDigits: 4 });

export function SessionCost({ sessionId }: { sessionId: string }) {
  const workspaceId = useWorkspaceId();
  const { data: stats, isError, errorUpdatedAt, dataUpdatedAt, isFetching, refetch } = useQuery({
    queryKey: ['session-cost', sessionId, workspaceId],
    queryFn: async () => {
      const response = await api.get<{ stats: Stats }>(`/models/usage/session/${encodeURIComponent(sessionId)}`);
      const stats = response?.stats;
      if (!stats || ![stats.requestCount, stats.totalCost, stats.totalInputTokens, stats.totalOutputTokens].every(Number.isFinite)) {
        throw new Error('Invalid session usage response');
      }
      return stats;
    },
    refetchInterval: 15000,
    retry: false,
  });
  const unavailable = isError || errorUpdatedAt > dataUpdatedAt;
  const retry = <button type="button" className="ml-2 underline disabled:opacity-60" disabled={isFetching} onClick={() => void refetch()}>
    {isFetching ? 'Retrying…' : 'Retry usage'}
  </button>;

  if (!stats) return <p data-testid="session-usage" role="status" className="text-sm text-on-surface-variant">
    {unavailable ? <>Session usage unavailable{retry}</> : 'Loading session usage…'}
  </p>;
  if (!stats.requestCount) return <p data-testid="session-usage" className="text-sm text-on-surface-variant">
    No session usage recorded{unavailable && <> · update unavailable{retry}</>}
  </p>;

  const rows = [
    { label: 'Recorded tokens', value: tokens.format(stats.totalInputTokens + stats.totalOutputTokens) },
    { label: 'Input tokens', value: tokens.format(stats.totalInputTokens) },
    { label: 'Output tokens', value: tokens.format(stats.totalOutputTokens) },
    { label: 'Cache reads (in input)', value: tokens.format(stats.cacheReadTokens ?? 0) },
    { label: 'Cache writes (in input)', value: tokens.format(stats.cacheCreationTokens ?? 0) },
    { label: 'Model requests', value: tokens.format(stats.requestCount) },
    {
      label: 'Recorded cost',
      value: stats.unknownCostRequests === stats.requestCount ? 'Unavailable' : usd.format(stats.totalCost),
    },
    { label: 'Reported cost', value: usd.format(stats.reportedCost ?? 0) },
    { label: 'Estimated cost', value: usd.format(stats.estimatedCost ?? 0) },
  ];

  return <div data-testid="session-usage" className="space-y-3 text-sm text-on-surface">
    <dl className="divide-y divide-outline-variant/50">
      {rows.map(({ label, value }) => <div key={label} className="flex flex-wrap justify-between gap-x-3 gap-y-1 py-2">
        <dt className="text-on-surface-variant">{label}</dt>
        <dd className="tabular-nums">{value}</dd>
      </div>)}
    </dl>
    {!!stats.unknownUsageRequests && <p>Missing token usage on {tokens.format(stats.unknownUsageRequests)} model requests.</p>}
    {!!stats.unknownCostRequests && <p>Missing cost on {tokens.format(stats.unknownCostRequests)} model requests.</p>}
    {unavailable && <p role="status">Update unavailable. Showing the last recorded usage.{retry}</p>}
  </div>;
}
