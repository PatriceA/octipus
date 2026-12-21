'use client';

import Link from 'next/link';
import { useRouter, useSearchParams } from 'next/navigation';
import { useRef, useState } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { PageHeader } from '@/components/ui/page-header';
import { api } from '@/lib/api';
import { useWorkspace } from '@/lib/workspace-context';
import { useWorkspaceLayout } from '@/lib/workspace-layout';
import { GoalRecovery } from '@/components/companion/goal-recovery';
import { CompanionChatEntry } from '@/components/companion/chat-entry';
import { useCompanionChat } from '@/hooks/useCompanionChat';
import { SupervisionSettings } from '@/components/companion/supervision-settings';
import type { CompanionGoalView as CompanionGoal, CompanionLinkView as CompanionSessionLink, CompanionActionView as CompanionAction, CompanionInstructionView, CompanionReportView } from '../../../src/shared/companion-supervision';

type ModelChoice = { name: string; modelId: string; isEnabled: boolean; supportsTools: boolean; provider: string };
const field = 'w-full rounded-xs border border-outline-variant bg-surface-container px-3 py-2 text-sm';
const button = 'rounded-xs border border-outline-variant px-3 py-2 text-sm hover:bg-surface-container-high disabled:opacity-50';

function CompanionWorkspacePage() {
  const { activeWorkspace } = useWorkspace();
  const companionChat = useCompanionChat();
  const cache = useQueryClient();
  const [request, setRequest] = useState('');
  const [outcome, setOutcome] = useState('');
  const [criteria, setCriteria] = useState('');
  const goalControls = useRef<HTMLDivElement>(null);
  const desktop = useWorkspaceLayout(state => state.layout === 'desktop');
  const params = useSearchParams();
  const router = useRouter();
  const goalId = params.get('goal');
  const validGoalId = goalId && /^[0-9a-f-]{36}$/i.test(goalId) ? goalId : null;
  const [classicSelection, setClassicSelection] = useState(validGoalId);
  const selected = desktop ? validGoalId : classicSelection;
  const view = params.get('view');
  const onGoals = !desktop || (view !== 'reports' && view !== 'supervision');
  const onReports = !desktop || view === 'reports';
  const onSupervision = !desktop || view === 'supervision';

  function viewHref(nextView: 'goals' | 'reports' | 'supervision', id = selected) {
    const next = new URLSearchParams(params.toString());
    if (nextView === 'goals') next.delete('view'); else next.set('view', nextView);
    if (id) next.set('goal', id); else next.delete('goal');
    return next.size ? `/companion?${next}` : '/companion';
  }

  function selectGoal(id: string) {
    if (desktop) router.push(viewHref('goals', id)); else setClassicSelection(id);
    setError('');
  }
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  const [projectPath, setProjectPath] = useState('');
  const [sessionId, setSessionId] = useState('');
  const [message, setMessage] = useState('');
  const keys = useRef(new Map<string, string>());
  const key = (intent: unknown) => { const text = JSON.stringify([activeWorkspace?.id, intent]); if (!keys.current.has(text)) keys.current.set(text, crypto.randomUUID()); return keys.current.get(text)!; };
  async function postIntent<T>(path: string, body: Record<string, unknown>, intent: unknown): Promise<T> {
    const text = JSON.stringify([activeWorkspace?.id, intent]);
    const result = await api.post<T>(path, { ...body, requestKey: key(intent) });
    keys.current.delete(text);
    return result;
  }
  const personal = activeWorkspace?.kind === 'personal';
  const goals = useQuery({ queryKey: ['companion', activeWorkspace?.id], queryFn: () => api.get<{ goals: CompanionGoal[] }>('/companion/goals'), enabled: personal && onGoals, refetchInterval: 5000 });
  const detail = useQuery({ queryKey: ['companion', activeWorkspace?.id, selected], queryFn: () => api.get<{ goal: CompanionGoal; links: CompanionSessionLink[] }>(`/companion/goals/${selected}`), enabled: personal && onGoals && !!selected, refetchInterval: 5000 });
  const actions = useQuery({ queryKey: ['companion', activeWorkspace?.id, selected, 'actions'], queryFn: () => api.get<{ actions: CompanionAction[] }>(`/companion/goals/${selected}/actions`), enabled: personal && onGoals && !!selected, refetchInterval: 5000 });
  const instructions = useQuery({ queryKey: ['companion', activeWorkspace?.id, 'instructions'], queryFn: () => api.get<{ instructions: CompanionInstructionView[] }>('/companion/instructions'), enabled: personal && onGoals, refetchInterval: 15000 });
  const generalReports = useQuery({ queryKey: ['companion', activeWorkspace?.id, 'reports'], queryFn: () => api.get<{ reports: CompanionReportView[] }>('/companion/reports'), enabled: personal && onReports, refetchInterval: 15000 });
  const reports = useQuery({ queryKey: ['companion', activeWorkspace?.id, selected, 'reports'], queryFn: () => api.get<{ reports: CompanionReportView[] }>(`/companion/goals/${selected}/reports`), enabled: personal && onGoals && !!selected, refetchInterval: 15000 });
  const models = useQuery({ queryKey: ['models', activeWorkspace?.id], queryFn: () => api.get<{ models: ModelChoice[] }>('/models'), enabled: personal && onSupervision });
  const sessions = useQuery({ queryKey: ['companion-sessions', activeWorkspace?.id], queryFn: () => api.get<{ sessions: { id: string; title: string | null }[] }>('/sessions?limit=100'), enabled: personal && onGoals });
  const goal = detail.data?.goal;
  const editable = goal && !['completed', 'cancelled'].includes(goal.state);
  async function change(run: () => Promise<unknown>) {
    setError(''); setBusy(true);
    try { await run(); await cache.invalidateQueries({ queryKey: ['companion', activeWorkspace?.id] }); }
    catch (error) { setError((error as Error).message); }
    finally { setBusy(false); }
  }
  const newGoalForm = <form className="space-y-3" onSubmit={event => { event.preventDefault(); void change(async () => {
    const created = await postIntent<CompanionGoal>('/companion/goals', { title: request.trim().slice(0, 100), request,
      outcome, acceptanceCriteria: criteria.split('\n').map(value => value.trim()).filter(Boolean) }, ['goal', request, outcome, criteria]);
    selectGoal(created.id); setRequest(''); setOutcome(''); setCriteria('');
  }); }}>
    <label className="block space-y-2">What would you like done?<textarea className={field} value={request} onChange={event => setRequest(event.target.value)} required maxLength={20_000} rows={3} /></label>
    <label className="block">Desired outcome<input className={field} value={outcome} onChange={event => setOutcome(event.target.value)} required maxLength={4000} /></label>
    <label className="block">Acceptance criteria, one per line<textarea className={field} value={criteria} onChange={event => setCriteria(event.target.value)} required maxLength={10_000} rows={2} /></label>
    <button className={button} disabled={busy || !request.trim()}>Create goal</button>
  </form>;

  return <div className="max-w-6xl space-y-6">
    <PageHeader title={desktop ? 'Goals & reports' : 'Companion'} description="Give your companion an outcome and follow its work across project sessions."
      actions={desktop && <Link className={button} href="/settings?tab=appearance">Companion preferences</Link>} />
    {personal && <DesktopPageNav label="Companion views" links={[
      { label: 'Goals', href: viewHref('goals'), active: onGoals },
      { label: 'Reports', href: viewHref('reports'), active: onReports },
      { label: 'Supervision', href: viewHref('supervision'), active: onSupervision },
    ]} />}
    {!personal ? <p>Choose a personal workspace to supervise your projects.</p> : <>
      {(!desktop || onSupervision) && companionChat.data?.supervisorSessionId && <CompanionChatEntry sessionId={companionChat.data.supervisorSessionId} />}
      {onSupervision && activeWorkspace && <SupervisionSettings key={activeWorkspace.id} workspaceId={activeWorkspace.id} models={models.data?.models ?? []} />}
      {onGoals && (error || goals.error || detail.error || actions.error) && <p role="alert" className="text-error">{error || (goals.error || detail.error || actions.error)?.message}</p>}
      {onGoals && (desktop ? <details className="space-y-3 rounded-lg border border-outline-variant p-3">
        <summary className="cursor-pointer text-sm font-medium">New goal</summary>
        {newGoalForm}
      </details> : newGoalForm)}
      {onGoals && !!instructions.data?.instructions?.length && <div className="space-y-2"><h2>Standing instructions</h2>{instructions.data.instructions.map(item => <div className="border-l-2 border-outline-variant pl-3 text-sm" key={item.id}>
        <p>“{item.quote}”</p><p className="text-on-surface-variant">From your message on {new Date(item.createdAt).toLocaleDateString()} · {item.text}</p>
        <button className="text-sm underline" disabled={busy} onClick={() => void change(() => api.delete(`/companion/instructions/${item.id}`))}>Remove</button></div>)}</div>}
      {desktop && onReports && generalReports.isLoading && <p role="status">Loading reports…</p>}
      {desktop && onReports && generalReports.isError && <p role="alert">Reports could not be loaded.</p>}
      {desktop && onReports && generalReports.isSuccess && !generalReports.data.reports?.length && <p>No reports yet.</p>}
      {onReports && !!generalReports.data?.reports?.length && <div className="space-y-2"><h2>Reports</h2>{generalReports.data.reports.map(report => <ReportRow key={report.id} report={report} />)}</div>}
      {onGoals && <div className="grid gap-6 md:grid-cols-[minmax(12rem,15rem)_minmax(0,1fr)]">
        <div className="space-y-2" aria-label="Goals">
          {goals.isLoading && <p>Loading goals…</p>}
          {goals.data?.goals?.length === 0 && <p>No goals yet.</p>}
          {goals.data?.goals?.map(item => <button key={item.id} className={`${button} block w-full text-left ${item.id === selected ? 'bg-surface-container-high' : ''}`} aria-pressed={selected === item.id} onClick={() => selectGoal(item.id)}>
            <span className="block">{item.title}</span><span className="text-xs text-on-surface-variant">{item.state.replaceAll('_', ' ')}</span>
          </button>)}
        </div>
        {desktop && selected && detail.isLoading && <p role="status">Loading goal…</p>}
        {goal && <section className="space-y-5" aria-label="Goal details">
          <div><h2 className="text-lg">{goal.title}</h2>
            {desktop && <p className="mb-2 text-sm font-medium text-primary">{goal.state.replaceAll('_', ' ')}</p>}
            <p className="whitespace-pre-wrap text-sm">{goal.outcome}</p>
          </div>
          {desktop && <div className="flex flex-wrap gap-3 text-sm">
            <Link href={viewHref('goals', null)} className="text-primary underline">Close goal</Link>
            {goal.state === 'needs_decision' && <button type="button" className="text-primary underline" onClick={() => goalControls.current?.focus()}>Review your decision</button>}
          </div>}
          <ul className="list-disc pl-5 text-sm">{goal.acceptanceCriteria.map((criterion, index) => <li key={`${index}-${criterion}`}>{criterion}</li>)}</ul>
          <p className="text-xs text-on-surface-variant">Protection level {goal.protectionLevel} · Revision {goal.revision}</p>
          {editable && <div className="flex flex-wrap gap-2">
            <button className={button} disabled={busy} onClick={() => void change(() => api.patch(`/companion/goals/${goal.id}`, { expectedRevision: goal.revision, state: goal.state === 'paused' ? 'active' : 'paused' }))}>{goal.state === 'paused' ? 'Resume supervision' : 'Pause supervision'}</button>
            <button className={button} disabled={busy} onClick={() => void change(() => api.patch(`/companion/goals/${goal.id}`, { expectedRevision: goal.revision, state: 'cancelled' }))}>Stop supervision</button>
            <label>Priority <select className={button} value={goal.priority} disabled={busy} onChange={event => void change(() => api.patch(`/companion/goals/${goal.id}`, { expectedRevision: goal.revision, priority: Number(event.target.value) }))}>{['Normal', 'Low', 'Medium', 'High'].map((text, index) => <option key={text} value={index}>{text}</option>)}</select></label>
          </div>}
          <div className="space-y-2"><h3>Project sessions</h3>{detail.data?.links?.map(link => <div key={link.id} className="space-x-2 text-sm"><Link className="underline" href={`/chat?session=${link.sessionId}`}>Open session</Link> · {link.purpose} · {link.active ? link.ownership : 'released'}{link.pipelineId && <Link className="ml-2 underline" href={`/pipelines?pipeline=${link.pipelineId}`}>Pipeline</Link>}
            {link.active && link.ownership === 'owner' && !link.pipelineId && editable && <>
              <button className={button} disabled={busy} onClick={() => void change(() => api.post(`/companion/goals/${goal.id}/control`, { sessionId: link.sessionId, state: 'paused' }))}>Pause session work</button>
              <button className={button} disabled={busy || goal.state === 'paused'} onClick={() => void change(async () => {
                await api.post(`/companion/goals/${goal.id}/control`, { sessionId: link.sessionId, state: 'active' });
                await postIntent(`/companion/goals/${goal.id}/messages`, { sessionId: link.sessionId, message: 'Continue the original authorized work from saved progress. Inspect current effects and checkpoint before retrying. Preserve completed work.' }, ['continue', goal.id, link.sessionId]);
              })}>Continue session work</button>
            </>}
          </div>)}</div>
          {editable && goal.state !== 'paused' && <>
            <form className="space-y-2" onSubmit={event => { event.preventDefault(); void change(() => postIntent(`/companion/goals/${goal.id}/sessions`, {
              expectedRevision: goal.revision, ...(projectPath ? { projectPath } : {}),
            }, ['start', goal.id, projectPath])); }}>
              <h3>Start a project session</h3>
              <p className="text-sm text-on-surface-variant">The session uses your topic routing, like any session you start.</p>
              <label className="block">Project directory (optional)<input className={field} value={projectPath} onChange={event => setProjectPath(event.target.value)} /></label>
              <button className={button} disabled={busy}>Start session</button>
            </form>
            <form className="space-y-2" onSubmit={event => { event.preventDefault(); void change(() => api.post(`/companion/goals/${goal.id}/adopt`, { expectedRevision: goal.revision, sessionId, purpose: goal.outcome })); }}>
              <label className="block">Adopt an existing session<select className={field} value={sessionId} onChange={event => setSessionId(event.target.value)} required><option value="">Choose a session</option>{sessions.data?.sessions?.map(item => <option key={item.id} value={item.id}>{item.title || item.id}</option>)}</select></label>
              <button className={button} disabled={busy || !sessionId}>Adopt session</button>
            </form>
            <form className="space-y-2" onSubmit={event => { event.preventDefault(); void change(async () => { await postIntent(`/companion/goals/${goal.id}/messages`, { sessionId, message }, ['message', goal.id, sessionId, message]); setMessage(''); }); }}>
              <label className="block">Send instructions to the selected session<textarea className={field} value={message} onChange={event => setMessage(event.target.value)} maxLength={20_000} required /></label>
              <button className={button} disabled={busy || !sessionId || !message.trim()}>Send instructions</button>
            </form>
          </>}
          {activeWorkspace && <div ref={goalControls} tabIndex={desktop ? -1 : undefined}><GoalRecovery key={`${activeWorkspace.id}:${goal.id}`} goal={goal} workspaceId={activeWorkspace.id} /></div>}
          {!!reports.data?.reports?.length && <div className="space-y-2"><h3>Reports</h3>{reports.data.reports.map(report => <ReportRow key={report.id} report={report} />)}</div>}
          <div className="space-y-2"><h3>Activity</h3>{actions.data?.actions?.map(action => <div className="border-l-2 border-outline-variant pl-3 text-sm" key={action.id}><p>{action.kind.replaceAll('_', ' ')} · {action.status}</p>{action.basis && <p className="text-on-surface-variant">Because you said “{action.basis.quote}”</p>}{action.result && <p className="whitespace-pre-wrap text-on-surface-variant">{action.result}</p>}</div>)}</div>
        </section>}
      </div>}
    </>}
  </div>;
}

function ReportRow({ report }: { report: CompanionReportView }) {
  return <div className="border-l-2 border-outline-variant pl-3 text-sm"><p className="whitespace-pre-wrap">{report.message}</p><p className="text-on-surface-variant">{report.decision === 'delivered' ? 'Sent to you' : 'Kept here'} · {report.reason}</p></div>;
}

export default function CompanionPage() {
  const { activeWorkspace } = useWorkspace();
  return <CompanionWorkspacePage key={activeWorkspace?.id ?? 'none'} />;
}
