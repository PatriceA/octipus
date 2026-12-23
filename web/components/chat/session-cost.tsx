'use client';
import { useQuery } from '@tanstack/react-query';
import { CircleAlert, LoaderCircle, RefreshCw } from 'lucide-react';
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
  const retry = <button type="button"
    className="inline-flex min-h-9 shrink-0 items-center gap-2 rounded-lg border border-outline-variant px-3 text-sm font-medium text-primary hover:bg-surface-container-high disabled:opacity-60"
    disabled={isFetching} onClick={() => void refetch()}>
    <RefreshCw size={14} aria-hidden />
    {isFetching ? 'Retrying…' : 'Retry usage'}
  </button>;

  const status = (message: string, warning: boolean) => <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl border border-outline-variant/70 bg-surface-container-low px-4 py-3">
    <p role="status" className="flex min-w-0 items-start gap-2 text-sm text-on-surface-variant">
      {warning ? <CircleAlert size={16} className="mt-0.5 shrink-0 text-warning" aria-hidden />
        : !stats && <LoaderCircle size={16} className="mt-0.5 shrink-0 motion-safe:animate-spin" aria-hidden />}
      <span>{message}</span>
    </p>
    {warning && retry}
  </div>;

  if (!stats?.requestCount) return <div data-testid="session-usage">
    {status(stats
      ? `No session usage recorded${unavailable ? ' · update unavailable' : ''}`
      : unavailable ? 'Session usage unavailable' : 'Loading session usage…', unavailable)}
  </div>;

  const summary = [
    { label: 'Recorded tokens', value: tokens.format(stats.totalInputTokens + stats.totalOutputTokens) },
    { label: 'Model requests', value: tokens.format(stats.requestCount) },
    {
      label: 'Recorded cost',
      value: stats.unknownCostRequests === stats.requestCount ? 'Unavailable' : usd.format(stats.totalCost),
    },
  ];
  const breakdowns = [
    { title: 'Token breakdown', rows: [
      { label: 'Input tokens', value: tokens.format(stats.totalInputTokens) },
      { label: 'Output tokens', value: tokens.format(stats.totalOutputTokens) },
      { label: 'Cache reads (in input)', value: tokens.format(stats.cacheReadTokens ?? 0) },
      { label: 'Cache writes (in input)', value: tokens.format(stats.cacheCreationTokens ?? 0) },
    ] },
    { title: 'Cost breakdown', rows: [
      { label: 'Reported cost', value: usd.format(stats.reportedCost ?? 0) },
      { label: 'Estimated cost', value: usd.format(stats.estimatedCost ?? 0) },
    ] },
  ];

  return <div data-testid="session-usage" className="min-w-0 space-y-3 text-sm">
    {unavailable && status('Update unavailable. Showing the last recorded usage.', true)}
    <dl className="grid grid-cols-[repeat(auto-fit,minmax(min(100%,9rem),1fr))] gap-2">
      {summary.map(({ label, value }) => <div key={label} className="min-w-0 rounded-xl border border-outline-variant/70 bg-surface-container-low px-3 py-2.5">
        <dt className="text-xs font-medium text-on-surface-variant">{label}</dt>
        <dd className="mt-1 text-base font-semibold tabular-nums [overflow-wrap:anywhere]">{value}</dd>
      </div>)}
    </dl>
    {(!!stats.unknownUsageRequests || !!stats.unknownCostRequests) && <div className="flex items-start gap-2 rounded-xl border border-outline-variant/70 px-3 py-2.5 text-xs text-on-surface-variant">
      <CircleAlert size={15} className="shrink-0 text-warning" aria-hidden />
      <div className="min-w-0 space-y-1">
        {!!stats.unknownUsageRequests && <p>Missing token usage on {tokens.format(stats.unknownUsageRequests)} model requests.</p>}
        {!!stats.unknownCostRequests && <p>Missing cost on {tokens.format(stats.unknownCostRequests)} model requests.</p>}
      </div>
    </div>}
    <div className="grid items-start grid-cols-[repeat(auto-fit,minmax(min(100%,16rem),1fr))] gap-2">
      {breakdowns.map(({ title, rows }) => <section key={title} className="min-w-0 rounded-xl border border-outline-variant/70 bg-surface-container-low px-3">
        <h3 className="pt-3 text-xs font-semibold">{title}</h3>
        <dl className="divide-y divide-outline-variant/50">
          {rows.map(({ label, value }) => <div key={label} className="flex flex-wrap justify-between gap-x-3 gap-y-1 py-2">
            <dt className="text-on-surface-variant">{label}</dt>
            <dd className="min-w-0 tabular-nums [overflow-wrap:anywhere]">{value}</dd>
          </div>)}
        </dl>
      </section>)}
    </div>
  </div>;
}
