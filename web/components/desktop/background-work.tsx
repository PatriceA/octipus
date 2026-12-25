import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Activity, X } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { useLocation, useNavigate } from 'react-router-dom';
import { workspaceRunsSchema, type WorkspaceRun } from '../../../src/shared/workspace-desk';
import type { GatewayEventType } from '../../../src/shared/gateway-protocol';
import { api } from '@/lib/api';
import { useGatewayMessages, useGatewayStatus } from '@/lib/gateway-context';
import { useWorkspace, useWorkspaceAccess } from '@/lib/workspace-context';
import { SessionLink } from './session-link';

const changed = new Set<GatewayEventType>([
  'agent.spawned', 'agent.completed', 'agent.stopped', 'session.stopped', 'chat.response', 'chat.error',
  'permission.request', 'permission.resolved', 'agent.approval_required', 'approval.resolved', 'pipeline.event',
]);
const actionClass = 'rounded-lg border border-outline-variant px-3 py-1.5 text-sm hover:bg-surface-container-high disabled:opacity-50';

function isLive(run: WorkspaceRun) {
  return run.running || run.pipeline?.status === 'running' || run.pipeline?.status === 'awaiting_approval';
}

function runState(run: WorkspaceRun) {
  if (run.needsInput) return 'Needs you';
  if (run.pipeline?.status === 'paused') return isLive(run) ? 'Chat working · pipeline paused' : 'Pipeline paused';
  if (run.pipeline?.pausing) return 'Pausing at a checkpoint';
  if (isLive(run)) return 'Working';
  return run.queued ? 'Queued' : 'No active work';
}

export function BackgroundWork() {
  const { activeWorkspace } = useWorkspace();
  if (!activeWorkspace || activeWorkspace.kind === 'remote') return null;
  return <WorkspaceWork key={activeWorkspace.id} workspaceId={activeWorkspace.id} />;
}

function WorkspaceWork({ workspaceId }: { workspaceId: string }) {
  const queryClient = useQueryClient();
  const dialog = useRef<HTMLDialogElement>(null);
  const closeButton = useRef<HTMLButtonElement>(null);
  const timer = useRef<number | null>(null);
  const [open, setOpen] = useState(false);
  const [closingView, setClosingView] = useState(false);
  const [pending, setPending] = useState<string | null>(null);
  const [notice, setNotice] = useState<{ id: string; action: 'pause' | 'resume'; text: string } | null>(null);
  const [error, setError] = useState('');
  const location = useLocation();
  const navigate = useNavigate();
  const connection = useGatewayStatus();
  const { canWrite } = useWorkspaceAccess();
  const sessionId = location.pathname === '/chat' ? new URLSearchParams(location.search).get('session') : null;
  const snapshot = useQuery({
    queryKey: ['workspace-live-work', workspaceId],
    queryFn: async () => {
      if (api.getWorkspaceId() !== workspaceId) throw new Error('The active workspace changed.');
      return workspaceRunsSchema.parse(await api.get('/sessions/desk?view=live', { retryRateLimit: false }));
    },
    refetchInterval: open ? 5_000 : 25_000,
    staleTime: 5_000,
    retry: false,
  });
  const { refetch } = snapshot;
  const runs = snapshot.data?.sessions ?? [];
  const session = runs.find(run => run.id === sessionId);
  const background = runs.filter(run => run.id !== sessionId);
  const running = background.filter(isLive).length;
  const queued = background.reduce((sum, run) => sum + run.queued, 0);
  const blocked = background.filter(run => run.needsInput).length;

  function refreshSoon() {
    if (timer.current !== null) return;
    timer.current = window.setTimeout(() => {
      timer.current = null;
      void refetch({ cancelRefetch: false });
      for (const key of ['workspace-desk', 'companion-threads', 'companion-messages']) {
        void queryClient.invalidateQueries({ queryKey: [key, workspaceId] }, { cancelRefetch: false });
      }
    }, 350);
  }

  useGatewayMessages(message => {
    if (message.type === 'chat.delivery' || message.type === 'permission.pending'
      || (message.type === 'replay' && message.gap)
      || (message.type === 'event' && changed.has(message.event.type))) refreshSoon();
  });

  useEffect(() => {
    if (connection === 'connected') void refetch({ cancelRefetch: false });
    return () => {
      if (timer.current !== null) window.clearTimeout(timer.current);
      timer.current = null;
    };
  }, [connection, refetch]);

  useEffect(() => {
    if (!notice) return;
    const timeout = window.setTimeout(() => setNotice(current => current === notice ? null : current), 15_000);
    return () => window.clearTimeout(timeout);
  }, [notice]);

  function show(closeView: boolean) {
    setClosingView(closeView);
    setError('');
    setOpen(true);
    dialog.current?.showModal();
    closeButton.current?.focus();
    void refetch({ cancelRefetch: false });
  }

  function close() {
    dialog.current?.close();
    setOpen(false);
  }

  function leave() {
    close();
    navigate('/');
  }

  async function control(run: WorkspaceRun, action: 'pause' | 'resume') {
    const id = run.pipeline?.id;
    if (!id || pending || api.getWorkspaceId() !== workspaceId) return;
    setError('');
    setNotice(null);
    setPending(id);
    try {
      const result = await api.post<{ pausing?: boolean; resuming?: boolean; message?: string }>(
        `/pipelines/${encodeURIComponent(id)}/${action}`, {},
      );
      if (action === 'pause' ? !result.pausing : !result.resuming) {
        setError(result.message || 'The pipeline did not accept the request.');
      } else {
        setNotice({ action, id, text: action === 'pause'
          ? 'Pause requested. The pipeline will pause at its next checkpoint.'
          : 'Resume requested. The pipeline state will update when the runtime confirms it.' });
      }
    } catch (reason) {
      setError(reason instanceof Error ? reason.message : String(reason));
    } finally {
      setPending(null);
      void refetch({ cancelRefetch: false });
    }
  }

  function controls(run: WorkspaceRun) {
    const pipeline = run.pipeline;
    if (!pipeline || !canWrite) return null;
    const awaiting = notice?.id === pipeline.id;
    const disabled = snapshot.isError || pending !== null;
    if (pipeline.status === 'running' && !pipeline.pausing) return <button type="button" className={actionClass}
      disabled={disabled || (awaiting && notice.action === 'pause')} onClick={() => void control(run, 'pause')}>Pause pipeline</button>;
    if (pipeline.status === 'paused') return <button type="button" className={actionClass}
      disabled={disabled || (awaiting && notice.action === 'resume')} onClick={() => void control(run, 'resume')}>Resume pipeline</button>;
    return null;
  }

  const shown = closingView ? (session ? [session] : []) : background;
  const pendingNotice = notice && shown.some(run => run.pipeline?.id === notice.id
    && (notice.action === 'pause' ? run.pipeline.status === 'running' : run.pipeline.status === 'paused'));

  return <>
    <button type="button" title="Background work" aria-haspopup="dialog"
      aria-label={`Background work${snapshot.isError ? ', status unavailable' : `, ${running} running, ${queued} queued`}`}
      className="relative" onClick={() => show(false)}>
      <Activity size={18} aria-hidden />
      {!snapshot.isError && (running || queued || blocked) > 0 && <span aria-hidden className="workspace-run-badge">{running || queued || blocked}</span>}
    </button>
    {sessionId && <button type="button" aria-label="Close session view" title="Close session view"
      onClick={() => show(true)}><X size={18} aria-hidden /></button>}
    <dialog ref={dialog} className="workspace-launcher workspace-work-dialog" aria-labelledby="workspace-work-title"
      onClose={() => setOpen(false)} onClick={event => { if (event.target === event.currentTarget) close(); }}>
      <div className="workspace-launcher-panel">
        <div className="flex items-center justify-between gap-3 px-4 py-3">
          <h2 id="workspace-work-title" className="text-base font-semibold">{closingView ? 'Close session view' : 'Background work'}</h2>
          <button ref={closeButton} type="button" aria-label="Dismiss" className="rounded-lg p-2 hover:bg-surface-container-high" onClick={close}><X size={18} aria-hidden /></button>
        </div>
        <div className="workspace-launcher-scroll space-y-3 px-4 pb-4">
          {snapshot.isPending && <p role="status" className="text-sm">Checking current work…</p>}
          {snapshot.isError && <p role="alert" className="text-sm text-error">Live work status is unavailable.{snapshot.data && ' Showing the last known state.'}
            {' '}<button type="button" className="underline" onClick={() => void refetch()}>Retry</button>
          </p>}
          {snapshot.data?.warnings.map(warning => <p key={warning} className="text-sm text-on-surface-variant">{warning}</p>)}
          {!closingView && snapshot.isSuccess && !shown.length && <p className="py-2 text-sm text-on-surface-variant">No background work in this workspace.</p>}
          {!closingView && shown.length > 0 && <p className="text-sm text-on-surface-variant">{running} running · {queued} queued{blocked > 0 && ` · ${blocked} need input`}</p>}
          {closingView && <p className="text-sm text-on-surface-variant">
            Closing this view leaves work running.{session && !session.pipeline && ' Pausing is available for pipelines at a checkpoint.'}
          </p>}
          {shown.map(run => <section key={run.id} className="space-y-2 rounded-xl border border-outline-variant/60 p-3" aria-label={run.title}>
            <SessionLink href={`/chat?session=${encodeURIComponent(run.id)}`} onOpen={close} className="block break-words font-medium text-primary">{run.title}</SessionLink>
            <p className="text-sm">{runState(run)}{run.queued > 0 && ` · ${run.queued} queued`}</p>
            {controls(run)}
          </section>)}
          {error && <p role="alert" className="text-sm text-error">{error}</p>}
          {pendingNotice && <p role="status" className="text-sm text-on-surface-variant">{notice.text}</p>}
          {closingView && <button type="button" className="rounded-lg bg-primary px-3 py-2 text-sm font-medium text-on-primary" onClick={leave}>Keep running and close view</button>}
        </div>
      </div>
    </dialog>
  </>;
}
