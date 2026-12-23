import { useState } from 'react';
import { api } from '@/lib/api';
import { useSessionMonitors } from './use-session-monitors';

const labels: Record<string, string> = { armed: 'Waiting', paused: 'Paused', ready: 'Ready to continue', delivering: 'Continuing', completed: 'Finished', cancelled: 'Cancelled', blocked: 'Needs review' };
export default function MonitorPanel({ sessionId }: { sessionId: string }) {
  const { data: rows = [], error: loadError, isPending, refetch } = useSessionMonitors(sessionId, { panel: true });
  const [error, setError] = useState('');
  const [pending, setPending] = useState<string | null>(null);
  async function control(id: string, action: string) {
    setPending(id); setError('');
    try {
      await api.post(`/sessions/${sessionId}/monitors/${id}/control`, { action });
      await refetch();
    } catch (err) { setError(err instanceof Error ? err.message : 'Could not update monitor'); }
    finally { setPending(null); }
  }
  if (!rows.length && !error && !loadError) return <p role="status" className="text-sm text-on-surface-variant">
    {isPending ? 'Loading monitors…' : 'No monitors for this session.'}
  </p>;
  const active = rows.filter(row => !['completed', 'cancelled'].includes(row.status));
  const visible = [...active, ...rows.filter(row => ['completed', 'cancelled'].includes(row.status)).slice(-3)];
  return <section className="space-y-3" aria-label="Session monitors">
    {active.length > 0 && <p className="text-sm text-primary">{active.length} open</p>}
    {loadError && <p role="alert" className="text-xs text-warning">Could not refresh monitors. {loadError.message} <button type="button" className="underline" onClick={() => void refetch()}>Retry</button></p>}
    {error && <p role="alert" className="text-xs text-warning">{error}</p>}
    {visible.map(row => <div key={row.id} className="space-y-2 rounded-xl bg-surface-container-low p-4 text-xs text-on-surface-variant">
      <div className="text-sm font-medium text-on-surface">{row.name}</div>
      <div className="text-on-surface-variant">{labels[row.status] ?? row.status} · {row.source.kind}</div>
      {row.lastCheckedAt && <div>Last checked {new Date(row.lastCheckedAt).toLocaleTimeString()}</div>}
      {row.status === 'armed' && <div>Next check {new Date(row.nextCheckAt).toLocaleTimeString()} · Deadline {new Date(row.deadline).toLocaleTimeString()}</div>}
      {row.lastError && <p className="text-warning">{row.lastError}</p>}
      <div className="flex gap-3">
        {row.status === 'armed' && <button disabled={pending === row.id} className="rounded-full bg-primary/10 px-3 py-2 text-primary hover:bg-primary/15" onClick={() => void control(row.id, 'pause')}>Pause</button>}
        {row.status === 'paused' && <button disabled={pending === row.id} className="rounded-full bg-primary/10 px-3 py-2 text-primary hover:bg-primary/15" onClick={() => void control(row.id, 'resume')}>Resume</button>}
        {['armed', 'paused', 'ready', 'blocked'].includes(row.status) && <button disabled={pending === row.id} className="rounded-full bg-primary/10 px-3 py-2 text-primary hover:bg-primary/15" onClick={() => void control(row.id, 'cancel')}>Cancel</button>}
      </div>
    </div>)}
  </section>;
}
