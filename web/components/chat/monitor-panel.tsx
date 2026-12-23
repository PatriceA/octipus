import { useEffect, useState } from 'react';
import { api } from '@/lib/api';

type Monitor = {
  id: string; name: string; status: string; source: { kind: string }; deadline: string;
  lastCheckedAt: string | null; nextCheckAt: string; lastError: string | null;
};
const labels: Record<string, string> = { armed: 'Waiting', paused: 'Paused', ready: 'Ready to continue', delivering: 'Continuing', completed: 'Finished', cancelled: 'Cancelled', blocked: 'Needs review' };
export default function MonitorPanel({ sessionId }: { sessionId: string | null }) {
  const [loaded, setLoaded] = useState(false);
  const [rows, setRows] = useState<Monitor[]>([]);
  const [error, setError] = useState('');
  const [pending, setPending] = useState<string | null>(null);
  const [refresh, setRefresh] = useState(0);
  useEffect(() => {
    if (!sessionId) return;
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    const read = async () => {
      try {
        const result = await api.get<{ monitors: Monitor[] }>(`/sessions/${sessionId}/monitors`);
        if (!disposed) { setLoaded(true); setRows(Array.isArray(result?.monitors) ? result.monitors : []); setError(''); }
      } catch (err) { if (!disposed) setError(err instanceof Error ? err.message : 'Could not load monitors'); }
      finally { if (!disposed) timer = setTimeout(read, 5000); }
    };
    void read();
    return () => { disposed = true; clearTimeout(timer); };
  }, [sessionId, refresh]);
  async function control(id: string, action: string) {
    setPending(id);
    try {
      await api.post(`/sessions/${sessionId}/monitors/${id}/control`, { action });
      setRefresh(n => n + 1);
    } catch (err) { setError(err instanceof Error ? err.message : 'Could not update monitor'); }
    finally { setPending(null); }
  }
  if (!sessionId) return null;
  if (!rows.length && !error) return <p role="status" className="text-sm text-on-surface-variant">
    {loaded ? 'No monitors for this session.' : 'Loading monitors…'}
  </p>;
  const active = rows.filter(row => !['completed', 'cancelled'].includes(row.status));
  const visible = [...active, ...rows.filter(row => ['completed', 'cancelled'].includes(row.status)).slice(-3)];
  return <section className="space-y-3" aria-label="Session monitors">
    {active.length > 0 && <p className="text-sm text-primary">{active.length} active</p>}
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
