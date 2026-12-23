import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import type { LearningCheckView } from '../../../src/shared/learning';
import { api } from '@/lib/api';

/** Receipt statuses that read better spelled out than as the raw status, by `kind:status`. */
const OUTPUT_LABELS: Record<string, string> = {
  'skill:merged': 'merged into an existing proposal',
  'skill:candidate': 'kept as a candidate',
  'knowledge:merged': 'merged into an existing lesson',
};

function outputLabel(output: { kind: string; status: string }): string {
  return OUTPUT_LABELS[`${output.kind}:${output.status}`] ?? output.status.replaceAll('_', ' ');
}

export default function LearningPanel({ sessionId }: { sessionId: string | null }) {
  const client = useQueryClient();
  const key = ['session-learning', sessionId];
  const query = useQuery({ queryKey: key, enabled: !!sessionId,
    queryFn: () => api.get<{ checks: LearningCheckView[] }>(`/sessions/${sessionId}/learning`), refetchInterval: 15_000 });
  const check = useMutation({ mutationFn: () => api.post(`/sessions/${sessionId}/learning`, {}),
    onSuccess: () => client.invalidateQueries({ queryKey: key }) });
  if (!sessionId) return null;
  const checks = query.data?.checks ?? [];
  const latest = checks[0];
  return <section className="space-y-3 text-sm" data-testid="learning-panel">
    <p className="font-medium text-primary">Latest check · {query.isError ? 'unavailable' : query.isLoading ? 'loading' : latest ? latest.stage?.replaceAll('_', ' ') ?? latest.status : 'no checks yet'}</p>
    <p className="my-2 text-on-surface-variant">Review recent work for lessons, memories and skill suggestions.</p>
    <button type="button" className="rounded-full bg-primary/10 px-4 py-2 text-primary" disabled={check.isPending || latest?.status === 'queued' || latest?.status === 'running'}
      onClick={() => check.mutate()}>Check recent work</button>
    {(query.isError || check.isError) && <p role="alert" className="mt-2 text-error">{String((query.error ?? check.error)?.message ?? 'Learning checks unavailable')}</p>}
    <div className="space-y-3">
      {checks.map(item => <div key={item.id} className="space-y-1 rounded-xl bg-surface-container-low p-3">
        <p>{item.title} · {item.status} · {new Date(item.createdAt).toLocaleString()}</p>
        <p className="text-on-surface-variant">{item.result?.reason ?? item.stage?.replaceAll('_', ' ')}</p>
        {item.error && <p className="text-error">{item.error}</p>}
        {item.result?.outputs?.map((output, index) => <p key={`${output.kind}-${index}`}>
          {output.kind}: {outputLabel(output)}{output.detail ? ` — ${output.detail}` : ''}
          {output.id && <span className="ml-1 text-on-surface-variant">({output.id})</span>}
        </p>)}
      </div>)}
    </div>
    <a href="/skills" className="mt-2 inline-block text-primary hover:underline">Review skills</a>
  </section>;
}
