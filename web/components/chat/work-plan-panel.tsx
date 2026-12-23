import { useEffect, useId, useState } from 'react';
import { ZodError } from 'zod';
import { Check, ChevronDown, Circle, CircleAlert, ListChecks, Loader2, MessageSquare, RefreshCw } from 'lucide-react';
import { api } from '@/lib/api';
import { Markdown } from '@/components/ui/markdown-renderer';
import { workPlanViewSchema, workPlanStateSchema, type WorkPlan, type WorkPlanState } from '../../../src/shared/work-plan';

interface Props {
  sessionId: string | null;
  running: boolean;
  onPlanMode: (enabled: boolean) => void;
}

/** Persistent work summary; polling also reconciles missed socket events. */
export default function WorkPlanPanel({ sessionId, running, onPlanMode }: Props) {
  const [state, setState] = useState<(WorkPlanState & { planMode?: boolean }) | null>(null);
  const [error, setError] = useState('');
  const [feedback, setFeedback] = useState('');
  const [sending, setSending] = useState(false);
  const [feedbackError, setFeedbackError] = useState('');
  // Notice is tied to the revision it was written for; a newer revision retires it.
  const [notice, setNotice] = useState<{ text: string; revision: number } | null>(null);
  const [refresh, setRefresh] = useState(0);
  const [editing, setEditing] = useState(false);
  // Plan-mode value we asked for; button stays disabled until the poll reflects it.
  const [requestedPlanMode, setRequestedPlanMode] = useState<boolean | null>(null);
  const [open, setOpen] = useState(true);
  const contentId = useId();
  const feedbackId = useId();
  // Parent remounts this panel per session (key=sessionId), so no reset-in-effect is needed.
  useEffect(() => {
    let disposed = false;
    let timer: ReturnType<typeof setTimeout>;
    if (!sessionId) return;
    const read = async () => {
      // Hidden tab: skip the request, keep the schedule.
      if (typeof document !== 'undefined' && document.hidden) { timer = setTimeout(read, 3000); return; }
      try {
        const result = workPlanViewSchema.parse(await api.get<unknown>(`/sessions/${sessionId}/plan`));
        if (!disposed) { setState(previous => previous && previous.revision > result.revision ? previous : result); setError(''); }
      } catch (e) {
        if (!disposed) setError(e instanceof ZodError ? 'The server returned a plan this version of the app cannot read.' : e instanceof Error ? e.message : 'Could not load plan');
      } finally {
        if (!disposed) timer = setTimeout(read, 3000);
      }
    };
    void read();
    return () => { disposed = true; clearTimeout(timer); };
  }, [sessionId, refresh]);
  const plan = state?.current;
  const done = plan?.steps.filter(step => step.status === 'done').length ?? 0;
  const current = plan?.steps.find(step => step.status === 'working' || step.status === 'blocked');
  async function submitFeedback() {
    if (!sessionId || !plan || !state || !feedback.trim()) return;
    setSending(true); setFeedbackError(''); setNotice(null);
    try {
      const updated = workPlanStateSchema.parse(await api.post<WorkPlanState>(`/sessions/${sessionId}/plan/feedback`, {
        text: feedback.trim(), planId: plan.id, revision: state.revision,
      }));
      setState(previous => previous && previous.revision > updated.revision ? previous : { ...updated, planMode: previous?.planMode });
      setFeedback(''); setEditing(false);
      setNotice({ text: 'Feedback saved. It remains pending until Octipus handles it.', revision: updated.revision });
    } catch (e) { setFeedbackError(e instanceof Error ? e.message : 'Feedback was not saved'); }
    finally { setSending(false); }
  }
  return <section className="work-plan-panel min-w-0 space-y-3" aria-label="Work plan">
    <div className="rounded-xl border border-outline-variant/70 bg-surface-container-low">
      <button type="button" className="flex w-full items-start gap-3 rounded-xl px-3 py-3 text-left hover:bg-surface-container-high"
        aria-expanded={open} aria-controls={contentId} onClick={() => setOpen(!open)}>
        <ListChecks size={18} className="mt-0.5 shrink-0 text-primary" aria-hidden />
        <span className="min-w-0 flex-1">
          <span className="block text-sm font-semibold">{plan ? `${done} of ${plan.steps.length} steps done` : 'Follow the work'}</span>
          {!open && current && <span className="mt-1 block text-xs text-on-surface-variant">{current.title}</span>}
        </span>
        <span className="flex items-center gap-1 text-xs text-primary">
          {open ? 'Collapse' : 'Open'}
          <ChevronDown size={16} className={open ? 'rotate-180' : undefined} aria-hidden />
        </span>
      </button>
      {!!plan?.steps.length && <div className="px-3 pb-3">
        <progress value={done} max={plan.steps.length} aria-label="Plan steps completed"
          className="block h-1 w-full appearance-none overflow-hidden rounded-full bg-surface-container-high [&::-moz-progress-bar]:bg-primary [&::-webkit-progress-bar]:bg-surface-container-high [&::-webkit-progress-value]:bg-primary" />
      </div>}
    </div>
    {error && <div className="flex flex-wrap items-center justify-between gap-2 rounded-xl border border-outline-variant/70 px-3 py-2.5">
      <p role="status" className="flex min-w-0 items-start gap-2 text-xs text-warning">
        <CircleAlert size={15} className="shrink-0" aria-hidden />
        <span>Plan unavailable. Previously loaded progress may be stale. {error}</span>
      </p>
      <button type="button" className="flex min-h-9 items-center gap-2 rounded-lg border border-outline-variant px-3 text-xs font-medium text-primary hover:bg-surface-container-high"
        onClick={() => setRefresh(n => n + 1)}><RefreshCw size={14} aria-hidden />Retry plan</button>
    </div>}
    <div id={contentId} hidden={!open} className="min-w-0 space-y-3">
      {open && <>
        {sessionId && state && <div className="space-y-2 rounded-xl border border-outline-variant/70 bg-surface-container-low p-3 text-xs text-on-surface-variant">
          <div className="flex flex-wrap items-center justify-between gap-2">
            <p className="min-w-0 flex-[1_1_15rem]">{state.planMode ? 'Plan mode · propose implementation without making changes.' : 'Normal work · Octipus may proceed within your permissions.'}</p>
            <button type="button" disabled={running || !!error || (requestedPlanMode !== null && requestedPlanMode !== !!state.planMode)}
              onClick={() => { setRequestedPlanMode(!state.planMode); onPlanMode(!state.planMode); }}
              className="min-h-9 rounded-lg border border-outline-variant px-3 font-medium text-primary hover:bg-surface-container-high disabled:opacity-50">
              {state.planMode ? 'Leave plan mode' : 'Enable plan-first mode'}
            </button>
          </div>
          {state.planMode && <p>Leaving plan mode only enables change tools. Send a message to approve and start implementation; tool permissions still apply.</p>}
        </div>}
        {!sessionId ? <p className="px-1 text-sm text-on-surface-variant">Describe an outcome to start. Plans for substantial work will appear here.</p>
          : !state && !error ? <p role="status" className="px-1 text-sm text-on-surface-variant">Loading plan…</p>
          : !plan && !error ? <p className="px-1 text-sm text-on-surface-variant">No plan published yet. Simple requests may not need one.</p> : null}
        {plan && <>
          <div className="min-w-0 space-y-1 px-1">
            <h3 className="text-base font-semibold leading-snug">{plan.title}</h3>
            <p className="text-sm text-on-surface-variant">{plan.goal}</p>
            {plan.kind === 'proposal' && <p className="text-xs font-medium text-primary">Proposed implementation · work has not started</p>}
          </div>
          <PlanDetails plan={plan} />
          <PlanSteps plan={plan} />
          {current?.status === 'working' && !running && <p className="px-1 text-xs text-warning">Last reported step is still open. This does not confirm execution is running.</p>}
          <div className="space-y-2 rounded-xl border border-outline-variant/70 bg-surface-container-low p-3">
            <button type="button" className="inline-flex min-h-9 items-center gap-2 rounded-lg border border-outline-variant px-3 text-sm font-medium text-primary hover:bg-surface-container-high"
              onClick={() => setEditing(!editing)} aria-expanded={editing}><MessageSquare size={15} aria-hidden />Adjust plan</button>
            {editing && <form onSubmit={e => { e.preventDefault(); void submitFeedback(); }} className="space-y-2">
              <label htmlFor={feedbackId} className="block text-sm font-medium">What should change?</label>
              <textarea id={feedbackId} value={feedback} maxLength={2000} onChange={e => setFeedback(e.target.value)}
                className="block min-h-24 w-full resize-y rounded-lg border border-outline-variant bg-surface-container px-3 py-2 text-sm" placeholder="Keep the current API and add a timeout check…" />
              <p className="text-xs text-on-surface-variant">Running tools may finish first. If the turn has ended, send a message to continue with your feedback.</p>
              <button type="submit" disabled={sending || !feedback.trim() || !!error} className="min-h-9 rounded-lg bg-primary px-3 text-sm font-medium text-on-primary disabled:opacity-50">{sending ? 'Saving…' : 'Send feedback'}</button>
            </form>}
            {feedbackError && <p role="alert" className="text-sm text-error">{feedbackError}</p>}
            {notice && notice.revision === state?.revision && <p role="status" className="text-xs text-primary">{notice.text}</p>}
            {!!plan.feedback.length && <div className="divide-y divide-outline-variant/50">
              <h4 className="pb-2 text-xs font-semibold">Feedback</h4>
              {plan.feedback.map(item => <div key={item.id} className="space-y-1 py-2 text-sm">
                <p className="whitespace-pre-wrap">{item.text}</p>
                <p className="text-xs text-primary">{item.status === 'pending' ? 'Pending' : item.status === 'applied' ? 'Applied to plan' : 'Needs clarification'}</p>
                {item.response && <p className="text-xs text-on-surface-variant">{item.response}</p>}
              </div>)}
            </div>}
          </div>
          <details className="rounded-xl border border-outline-variant/70 px-3 text-xs text-on-surface-variant">
            <summary className="cursor-pointer py-2.5 font-medium">Revisions · {plan.history.length}</summary>
            <ul className="space-y-2 pb-3">{plan.history.slice().reverse().map(h => <li key={h.revision}>v{h.revision} · {h.summary}</li>)}</ul>
          </details>
        </>}
        {!!state?.previous.length && <details className="rounded-xl border border-outline-variant/70 px-3 text-xs text-on-surface-variant">
          <summary className="cursor-pointer py-2.5 font-medium">Previous plans · {state.previous.length}</summary>
          {state.previous.slice().reverse().map(old => <details className="border-t border-outline-variant/50" key={old.id}>
            <summary className="cursor-pointer py-2.5">{old.title}</summary>
            <div className="space-y-2 pb-3"><PlanDetails plan={old} /><PlanSteps plan={old} /></div>
          </details>)}
        </details>}
      </>}
    </div>
  </section>;
}

function PlanSteps({ plan }: { plan: WorkPlan }) {
  return <ol className="divide-y divide-outline-variant/50 overflow-hidden rounded-xl border border-outline-variant/70 bg-surface-container-low">
    {plan.steps.map(step => <li key={step.id} className={step.status === 'working' ? 'bg-primary-container/35' : undefined}>
      <details className="group">
        <summary className="flex cursor-pointer list-none items-start gap-2.5 px-3 py-2.5 text-sm hover:bg-surface-container-high/50 [&::-webkit-details-marker]:hidden">
          {step.status === 'done' ? <Check size={16} className="mt-0.5 shrink-0 text-primary" aria-hidden />
            : step.status === 'working' ? <Loader2 size={16} className="mt-0.5 shrink-0 text-primary" aria-hidden />
            : step.status === 'blocked' ? <CircleAlert size={16} className="mt-0.5 shrink-0 text-warning" aria-hidden />
            : <Circle size={15} className="mt-0.5 shrink-0 text-on-surface-variant" aria-hidden />}
          <span className="min-w-0 flex-1">
            <span className="font-medium">{step.title}</span>
            <span className="mt-0.5 block text-xs capitalize text-on-surface-variant">{step.status === 'done' ? 'Work completed' : step.status}</span>
          </span>
          <ChevronDown size={16} className="mt-0.5 shrink-0 text-on-surface-variant group-open:rotate-180" aria-hidden />
        </summary>
        <p className="whitespace-pre-wrap px-3 pb-3 pl-10 text-xs text-on-surface-variant">{step.evidence || 'No evidence or checks recorded yet.'}</p>
      </details>
    </li>)}
  </ol>;
}

function PlanDetails({ plan }: { plan: WorkPlan }) {
  if (!plan.details) return null;
  return <details className="group min-w-0 rounded-xl border border-outline-variant/70 bg-surface-container-low px-3">
    <summary className="flex cursor-pointer list-none items-center justify-between gap-2 py-2.5 text-sm font-medium text-primary [&::-webkit-details-marker]:hidden">
      Implementation plan
      <ChevronDown size={16} className="shrink-0 group-open:rotate-180" aria-hidden />
    </summary>
    <div className="min-w-0 border-t border-outline-variant/50 py-3 text-sm [&_pre]:max-w-full [&_pre]:overflow-x-auto"><Markdown content={plan.details} /></div>
  </details>;
}
