'use client';

import {
  ArrowLeft,
  CheckCircle,
  GitCompare,
  RefreshCw,
  XCircle,
} from 'lucide-react';
import { useQuery } from '@tanstack/react-query';
import Link from 'next/link';
import { useRouter, useSearchParams } from 'next/navigation';
import { lazy, Suspense, useState } from 'react';
import { ResultsTable } from '@/components/eval/ResultsTable';
import { ScoreBar } from '@/components/eval/ScoreBar';
import { Card, CardContent } from '@/components/ui/card';
import { api } from '@/lib/api';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { cn, formatDate } from '@/lib/utils';

// The charts are recharts (most of this page's weight): they load in their
// own chunk, after the results they summarise are on screen.
const PassRateDonut = lazy(() => import('@/components/eval/EvalCharts').then((m) => ({ default: m.PassRateDonut })));
const AssertionBreakdown = lazy(() => import('@/components/eval/EvalCharts').then((m) => ({ default: m.AssertionBreakdown })));
const LatencyHistogram = lazy(() => import('@/components/eval/EvalCharts').then((m) => ({ default: m.LatencyHistogram })));

interface AssertionResult {
  type: string;
  passed: boolean;
  expected: unknown;
  actual: unknown;
  score: number;
  message?: string;
}

interface EvalResult {
  suiteId: string;
  testId: string;
  input: string;
  output: string;
  assertions: AssertionResult[];
  passed: boolean;
  score: number;
  latencyMs: number;
  tokenCount?: { input: number; output: number };
  metadata?: Record<string, unknown>;
  timestamp: string;
}

interface EvalSuite {
  suite: string;
  totalTests: number;
  passed: number;
  failed: number;
  score: number;
  results: EvalResult[];
  duration: number;
  timestamp: string;
}

interface EvalDetail {
  id: string;
  filename: string;
  timestamp: string;
  suites: EvalSuite[];
  summary: {
    totalSuites: number;
    totalTests: number;
    totalPassed: number;
    totalFailed: number;
    averageScore?: number;
    passRate?: number;
  };
}

type FilterType = 'all' | 'passed' | 'failed';

export default function EvalDetailPage() {
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const _router = useRouter();
  const id = useSearchParams().get('id') ?? '';

  const [filter, setFilter] = useState<FilterType>('all');
  const [activeSuite, setActiveSuite] = useState<string | null>(null);
  const [assertionTypeFilter, setAssertionTypeFilter] = useState<string>('');

  const {
    data,
    isLoading: loading,
    error: queryError,
  } = useQuery({
    queryKey: ['eval-result', id],
    queryFn: () => api.get<EvalDetail>(`/eval/results/${encodeURIComponent(id)}`),
    enabled: !!id,
  });
  const error = queryError ? (queryError as Error).message : '';
  // First suite is the default selection until the user picks another.
  const selectedSuite = activeSuite ?? data?.suites[0]?.suite ?? null;

  if (loading) {
    return (
      <div className="flex items-center justify-center py-20">
        <RefreshCw className="w-6 h-6 animate-spin text-on-surface-variant" />
      </div>
    );
  }

  if (error || !data) {
    return (
      <div className="space-y-4">
        <Link
          href="/eval"
          className="inline-flex items-center gap-1.5 text-sm text-on-surface-variant hover:text-on-surface"
        >
          <ArrowLeft className="w-4 h-4" />
          Back to Evaluations
        </Link>
        <div className="bg-error-container/60 border border-error/40 rounded-xl px-4 py-3 text-error text-sm">
          {error || 'Eval result not found'}
        </div>
      </div>
    );
  }

  const currentSuite = data.suites.find(s => s.suite === selectedSuite) || data.suites[0];
  const allResults = currentSuite?.results || [];

  // Collect unique assertion types for filter
  const assertionTypes = new Set<string>();
  for (const r of allResults) {
    for (const a of r.assertions) {
      assertionTypes.add(a.type);
    }
  }

  return (
    <div className="space-y-6">
      {/* Back + header */}
      <div>
        <Link
          href="/eval"
          className="inline-flex items-center gap-1.5 text-sm text-on-surface-variant hover:text-on-surface mb-3"
        >
          <ArrowLeft className="w-4 h-4" />
          Back to Evaluations
        </Link>

        <div className="flex items-center justify-between">
          <div className="flex items-center gap-3">
            <div>
              {desktop ? <h1 className="text-2xl font-semibold tracking-tight">Evaluation result</h1>
                : <h1 className="text-base font-semibold lowercase"><span className="text-outline">octi:</span><span className="text-on-surface">~/eval/{data.suites.length === 1 ? data.suites[0].suite : 'run'}</span><span className="text-primary font-bold"> $</span><span aria-hidden className="term-caret" /></h1>}
              <p className="text-sm text-on-surface-variant" suppressHydrationWarning>
                {formatDate(data.timestamp)}
              </p>
            </div>
          </div>
          <Link
            href={`/eval/compare?ids=${id}`}
            className="px-3 py-2 border border-outline-variant/10 text-on-surface/80 rounded-lg hover:bg-surface-container flex items-center gap-2 text-sm"
          >
            <GitCompare className="w-4 h-4" />
            Compare
          </Link>
        </div>
      </div>

      {/* Summary bar */}
      <div className="grid grid-cols-2 sm:grid-cols-5 gap-4">
        <Card>
          <CardContent className="py-3 text-center">
            <p className="text-2xl font-bold text-on-surface">{data.summary.totalTests}</p>
            <p className="text-xs text-on-surface-variant">Tests</p>
          </CardContent>
        </Card>
        <Card>
          <CardContent className="py-3 text-center">
            <p className="text-2xl font-bold text-tertiary">{data.summary.totalPassed}</p>
            <p className="text-xs text-on-surface-variant">Passed</p>
          </CardContent>
        </Card>
        <Card>
          <CardContent className="py-3 text-center">
            <p className="text-2xl font-bold text-error">{data.summary.totalFailed}</p>
            <p className="text-xs text-on-surface-variant">Failed</p>
          </CardContent>
        </Card>
        <Card>
          <CardContent className="py-3 text-center">
            <ScoreBar score={data.summary.passRate ?? data.summary.averageScore ?? 0} />
            <p className="text-xs text-on-surface-variant mt-1">Score</p>
          </CardContent>
        </Card>
        <Card>
          <CardContent className="py-3 text-center">
            <p className="text-2xl font-bold text-on-surface">
              {data.suites.reduce((s, suite) => s + (suite.duration || 0), 0) > 1000
                ? `${(data.suites.reduce((s, suite) => s + (suite.duration || 0), 0) / 1000).toFixed(1)}s`
                : `${data.suites.reduce((s, suite) => s + (suite.duration || 0), 0)}ms`}
            </p>
            <p className="text-xs text-on-surface-variant">Duration</p>
          </CardContent>
        </Card>
      </div>

      {/* Charts */}
      {currentSuite && (
        <Suspense fallback={null}>
          <div className="grid grid-cols-1 md:grid-cols-3 gap-4">
            <PassRateDonut passed={currentSuite.passed} failed={currentSuite.failed} />
            <AssertionBreakdown results={allResults} />
            <LatencyHistogram results={allResults} />
          </div>
        </Suspense>
      )}

      {/* Suite tabs (if multiple) */}
      {data.suites.length > 1 && (
        <div className="flex gap-1 border-b border-outline-variant/10">
          {data.suites.map(suite => (
            <button
              key={suite.suite}
              onClick={() => setActiveSuite(suite.suite)}
              className={cn(
                'px-4 py-2 text-sm font-medium border-b-2 transition-colors cursor-pointer',
                selectedSuite === suite.suite
                  ? 'border-primary text-primary'
                  : 'border-transparent text-on-surface-variant hover:text-on-surface'
              )}
            >
              {suite.suite}
              <span className={cn(
                'ml-2 text-xs px-1.5 py-0.5 rounded-full',
                suite.failed > 0
                  ? 'bg-error-container/60 text-error'
                  : 'bg-tertiary-container/60 text-tertiary'
              )}>
                {suite.passed}/{suite.totalTests}
              </span>
            </button>
          ))}
        </div>
      )}

      {/* Filter bar */}
      <div className="flex flex-wrap items-center gap-3">
        <div className="flex items-center gap-1 bg-surface-container-high rounded-lg p-1">
          {(['all', 'passed', 'failed'] as FilterType[]).map(f => (
            <button
              key={f}
              onClick={() => setFilter(f)}
              className={cn(
                'px-3 py-1.5 text-sm rounded-md transition-colors capitalize cursor-pointer',
                filter === f
                  ? 'bg-surface-container-high text-on-surface shadow-xs'
                  : 'text-on-surface-variant hover:text-on-surface'
              )}
            >
              {f === 'all' && 'All'}
              {f === 'passed' && (
                <span className="flex items-center gap-1"><CheckCircle className="w-3 h-3" /> Passed</span>
              )}
              {f === 'failed' && (
                <span className="flex items-center gap-1"><XCircle className="w-3 h-3" /> Failed</span>
              )}
            </button>
          ))}
        </div>

        {assertionTypes.size > 0 && (
          <select
            value={assertionTypeFilter}
            onChange={e => setAssertionTypeFilter(e.target.value)}
            className="px-3 py-1.5 text-sm bg-surface-container-high border-0 rounded-lg text-on-surface/80"
          >
            <option value="">All assertion types</option>
            {Array.from(assertionTypes).map(type => (
              <option key={type} value={type}>{type.replace(/_/g, ' ')}</option>
            ))}
          </select>
        )}
      </div>

      {/* Results Table */}
      <ResultsTable
        results={allResults}
        filter={filter}
        assertionTypeFilter={assertionTypeFilter || undefined}
      />
    </div>
  );
}
