'use client';

import { CheckCircle2, Circle, ExternalLink, Loader2, MinusCircle, XCircle } from 'lucide-react';
import { useCallback, useEffect, useRef, useState } from 'react';
import { api, ApiError } from '@/lib/api';
import { matchesModelConfig, matchesOllamaModel } from '../../../src/shared/onboarding/plan';
import type { ApiCall, OnboardingState, PlanStep } from '../../../src/shared/onboarding/types';

export type StepStatus = 'pending' | 'running' | 'waiting' | 'done' | 'failed' | 'skipped' | 'blocked';
export interface StepResult { status: StepStatus; message?: string }
export interface VerifiedSetup { state: OnboardingState; searchReady?: boolean; chatConnectionChanged: boolean }

/** A route answering 200 with `{ error }` or `{ success: false }` did not do the thing either. */
function failure(res: unknown): string | null {
  if (!res || typeof res !== 'object') return null;
  const r = res as { error?: unknown; success?: unknown; errors?: Record<string, unknown> };
  if (r.errors && typeof r.errors === 'object') {
    const messages = Object.values(r.errors).filter((value): value is string => typeof value === 'string' && value.length > 0);
    if (messages.length) return messages.join('; ');
  }
  if (typeof r.error === 'string' && r.error) return r.error;
  if (r.success === false) return 'The check did not pass';
  return null;
}

async function call(c: ApiCall, extra?: Record<string, unknown>): Promise<unknown> {
  const body = extra ? { ...(c.body as object | undefined), ...extra } : c.body;
  switch (c.method) {
    case 'GET': return api.get(c.path);
    case 'POST': return api.post(c.path, body);
    case 'PUT': return api.put(c.path, body);
    case 'PATCH': return api.patch(c.path, body);
    case 'DELETE': return api.delete(c.path);
  }
}

function connected(step: Extract<PlanStep, { kind: 'connect' }>, s: OnboardingState): boolean {
  // The mailbox is the one sign-in a plan asks for.
  return 'mailbox' in step.doneWhen && Boolean(s.mailbox);
}

const icon = (status: StepStatus) => {
  switch (status) {
    case 'done': return <CheckCircle2 className="w-4 h-4 text-tertiary" aria-label="done" />;
    case 'failed': return <XCircle className="w-4 h-4 text-error" aria-label="failed" />;
    case 'blocked': return <MinusCircle className="w-4 h-4 text-warning" aria-label="blocked" />;
    case 'skipped': return <MinusCircle className="w-4 h-4 text-on-surface-variant" aria-label="skipped" />;
    case 'running': return <Loader2 className="w-4 h-4 animate-spin text-primary" aria-label="running" />;
    case 'waiting': return <Circle className="w-4 h-4 text-warning" aria-label="waiting for you" />;
    default: return <Circle className="w-4 h-4 text-on-surface-variant/50" aria-label="not started" />;
  }
};

/** Read the server after setup writes and check the requested state. */
async function verify(step: Extract<PlanStep, { kind: 'verify' }>, onVerified: (setup: VerifiedSetup) => void): Promise<string | null> {
  const state = await api.get<OnboardingState>('/onboarding');
  const problems: string[] = [];
  if (step.requireChat && !state.models.chatAssigned) problems.push('A chat model is still missing.');
  const unconfirmed = Object.entries(step.bindings).filter(([lane, model]) => state.models.byTopic[lane] !== model).map(([lane]) => lane);
  if (unconfirmed.length > 0) problems.push(`Check these model assignments in Topic assignments: ${unconfirmed.join(', ')}.`);
  const changedOllamaModels = Object.entries(step.ollamaModels).filter(([name, expected]) => !matchesOllamaModel(state.models.ollamaModels?.[name], expected));
  for (const [name] of changedOllamaModels) problems.push(`The current Ollama connection for "${name}" needs review in Models.`);
  const changedModelConfigs = Object.entries(step.modelConfigs).filter(([name, expected]) => !matchesModelConfig(state.models.modelConfigs?.[name], expected));
  for (const [name] of changedModelConfigs) problems.push(`The current configuration for "${name}" needs review in Models.`);
  const probe = step.keptChatProbe;
  const current = state.models.connection;
  const changedProbe = Boolean(probe && (!current || probe.provider !== current.provider || probe.modelId !== current.modelId
    || probe.endpoint !== current.endpoint || probe.apiKeyRef !== current.apiKeyRef));
  if (changedProbe) problems.push('The saved chat connection changed during setup. Review it in Models.');
  const missing = step.modules.filter(({ id }) => !state.modules?.enabled.includes(id)).map(({ title }) => title);
  if (missing.length > 0) problems.push(`These modules are still off: ${missing.join(', ')}.`);
  if (step.heartbeat && !state.heartbeat.serverEnabled) problems.push('The server heartbeat is still off.');
  if (step.tasksWrite && state.permissions.tasksWrite !== 'ALLOW') problems.push('Scheduled work still needs Tasks → Write set to Allow.');
  if (step.messagingSend && state.permissions.messagingSend !== 'ALLOW') problems.push('Messaging → Send is still required to notify you in chat.');
  let searchReady: boolean | undefined;
  if (step.documentSearch) {
    if (!state.models.embeddingReady) {
      searchReady = false;
      problems.push('Document search is still waiting for an embedding model.');
    } else {
      try {
        const search = await api.get<{ ready: boolean; reason?: string }>('/knowledge/readiness', { once: true });
        searchReady = search.ready === true;
        if (!searchReady) problems.push(search.reason ?? 'Document search did not pass its self-check.');
      } catch (err) {
        searchReady = false;
        const reason = err instanceof ApiError && typeof err.body.reason === 'string' ? err.body.reason : (err as Error).message;
        problems.push(`Document search could not be verified. ${reason}`);
      }
    }
  }
  const chatConnectionChanged = changedProbe || [...changedOllamaModels, ...changedModelConfigs].some(([name]) => name === step.bindings.everyday);
  onVerified({ state, searchReady, chatConnectionChanged });
  return problems.length ? problems.join(' ') : null;
}

/**
 * Runs the plan, one step at a time, through the ordinary routes. A failed
 * step stops only the steps that depend on it; a step that needs the person
 * (a sign-in or a code) waits for them, and can be skipped. External actions
 * stay blocked until a fresh plan observes that they have been resolved.
 */
export function PlanRunner({ steps, onFinished, onStep, onVerified }: {
  steps: PlanStep[];
  onFinished: (results: Record<string, StepResult>) => void;
  onVerified: (setup: VerifiedSetup) => void;
  /** Each change of a step's status, for the companion to react to. */
  onStep?: (step: PlanStep, status: StepStatus, done: number) => void;
}) {
  const [results, setResults] = useState<Record<string, StepResult>>(() => Object.fromEntries(steps.map((s) => [s.id, { status: 'pending' as StepStatus }])));
  const [index, setIndex] = useState(0);
  const [code, setCode] = useState('');
  const started = useRef(-1);
  const set = useCallback((id: string, r: StepResult) => setResults((prev) => ({ ...prev, [id]: r })), []);

  // Tell the companion about each status change, once (compared with the last render).
  const seen = useRef<Record<string, StepStatus>>({});
  useEffect(() => {
    const finished = Object.values(results).filter((x) => x.status === 'done').length;
    for (const step of steps) {
      const status = results[step.id]?.status;
      if (!status || seen.current[step.id] === status) continue;
      seen.current[step.id] = status;
      if (status !== 'pending') onStep?.(step, status, finished);
    }
  }, [results, steps, onStep]);
  const next = useCallback(() => setIndex((i) => i + 1), []);

  const current = steps[index];

  // One step at a time: each index runs once, then moves the index on (or
  // waits for the person). Async, so its state updates land after the effect.
  const runStep = async (i: number) => {
    const step = steps[i];
    if (!step) {
      onFinished(results);
      return;
    }
    // Keep an external action marked blocked, even if it also has an earlier prerequisite.
    if (step.kind === 'blocked') {
      set(step.id, { status: 'blocked' });
      next();
      return;
    }
    const blocked = step.dependsOn?.find((d) => results[d]?.status !== 'done');
    if (blocked) {
      set(step.id, { status: 'skipped', message: `Skipped: "${steps.find((s) => s.id === blocked)?.title}" did not finish.` });
      next();
      return;
    }
    if (step.kind === 'done') {
      set(step.id, { status: 'done', message: 'Already set up.' });
      next();
      return;
    }
    if (step.kind === 'connect' || step.kind === 'code') {
      set(step.id, { status: 'waiting' });
      return;
    }
    set(step.id, { status: 'running' });
    try {
      const err = step.kind === 'verify' ? await verify(step, onVerified) : failure(await call(step.call));
      set(step.id, err ? { status: 'failed', message: err } : { status: 'done', message: step.kind === 'api' ? step.reveal : undefined });
    } catch (err) {
      set(step.id, { status: 'failed', message: (err as Error).message });
    }
    next();
  };

  useEffect(() => {
    if (started.current === index) return;
    started.current = index;
    void Promise.resolve().then(() => runStep(index));
    // eslint-disable-next-line react-hooks/exhaustive-deps -- runs once per step index
  }, [index]);

  // At most one sign-in watcher; it stops when the runner goes away.
  const watcher = useRef<ReturnType<typeof setInterval> | null>(null);
  const stopWatching = () => {
    if (watcher.current) clearInterval(watcher.current);
    watcher.current = null;
  };
  useEffect(() => stopWatching, []);
  const indexRef = useRef(index);
  useEffect(() => { indexRef.current = index; }, [index]);

  const finishWaiting = (status: StepStatus, message?: string, stepId?: string) => {
    if (!current) return;
    // A late watcher (or a second click) for a step already left behind changes nothing.
    if (stepId && steps[indexRef.current]?.id !== stepId) return;
    stopWatching();
    set(current.id, { status, message });
    setCode('');
    next();
  };

  const connect = async (step: Extract<PlanStep, { kind: 'connect' }>) => {
    try {
      const res = (await call(step.start)) as { url?: string; error?: string };
      if (!res?.url) throw new Error(res?.error || 'No sign-in address came back');
      const popup = window.open(res.url, 'onboarding-connect', 'width=600,height=700,left=200,top=100');
      stopWatching();
      watcher.current = setInterval(async () => {
        if (popup && !popup.closed) return;
        stopWatching();
        try {
          const state = await api.get<OnboardingState>('/onboarding');
          if (connected(step, state)) finishWaiting('done', undefined, step.id);
          else if (steps[indexRef.current]?.id === step.id) set(step.id, { status: 'waiting', message: 'Not connected yet. Try again, or skip it and connect later.' });
        } catch (err) {
          if (steps[indexRef.current]?.id === step.id) set(step.id, { status: 'waiting', message: `Could not check the sign-in. ${(err as Error).message}` });
        }
      }, 1000);
    } catch (err) {
      set(step.id, { status: 'waiting', message: (err as Error).message });
    }
  };

  const submitCode = async (step: Extract<PlanStep, { kind: 'code' }>) => {
    try {
      const res = await call({ method: step.call.method, path: step.call.path }, { [step.call.field]: code.trim() });
      const err = failure(res);
      if (err) set(step.id, { status: 'waiting', message: err });
      else finishWaiting('done');
    } catch (err) {
      set(step.id, { status: 'waiting', message: (err as Error).message });
    }
  };

  return (
    <ol className="space-y-2" aria-label="Setting up">
      {steps.map((step, i) => {
        const r = results[step.id];
        const active = i === index && r?.status === 'waiting';
        return (
          <li key={step.id} className="rounded-lg border border-outline-variant/30 px-3 py-2" data-step={step.id} data-status={r?.status}>
            <div className="flex items-start gap-2">
              <span className="mt-0.5">{icon(r?.status ?? 'pending')}</span>
              <div className="min-w-0 flex-1">
                <p className="text-sm text-on-surface">{step.title}</p>
                {step.detail && <p className="text-xs text-on-surface-variant">{step.detail}</p>}
                {r?.message && (
                  <p role={r.status === 'failed' || r.status === 'waiting' ? 'alert' : undefined}
                    className={`text-xs mt-1 ${r.status === 'failed' ? 'text-error' : r.status === 'done' ? 'text-on-surface font-mono' : 'text-on-surface-variant'}`}>{r.message}</p>
                )}
                {active && step.kind === 'connect' && (
                  <div className="mt-2 flex gap-2">
                    <button type="button" onClick={() => connect(step)} className="rounded-full bg-primary px-3 py-1 text-xs text-on-primary">Connect</button>
                    <button type="button" onClick={() => finishWaiting('skipped', 'Skipped: connect it later.')} className="text-xs text-on-surface-variant underline">Skip</button>
                  </div>
                )}
                {active && step.kind === 'code' && (
                  <div className="mt-2 space-y-2">
                    <p className="text-xs text-on-surface-variant">{step.prompt}</p>
                    <div className="flex gap-2">
                      <input
                        value={code}
                        onChange={(e) => setCode(e.target.value)}
                        aria-label="Link code"
                        className="w-32 rounded-md border border-outline-variant/40 bg-surface px-2 py-1 text-sm font-mono uppercase"
                      />
                      <button type="button" disabled={code.trim().length < 6} onClick={() => submitCode(step)} className="rounded-full bg-primary px-3 py-1 text-xs text-on-primary disabled:opacity-50">Link</button>
                      <button type="button" onClick={() => finishWaiting('skipped', 'Skipped: link it later under Settings → Channels.')} className="text-xs text-on-surface-variant underline">Skip</button>
                    </div>
                  </div>
                )}
                {step.kind === 'blocked' && <BlockedAction step={step} />}
              </div>
            </div>
          </li>
        );
      })}
    </ol>
  );
}

export function BlockedAction({ step }: { step: Extract<PlanStep, { kind: 'blocked' }> }) {
  return (
    <span className="flex flex-wrap gap-x-2 text-xs">
      <span className="text-warning">{step.owner === 'admin' ? 'Administrator action' : 'Your action'}</span>
      {step.action && <a href={step.action.href} target="_blank" rel="noreferrer" className="inline-flex items-center gap-1 text-primary underline">
        {step.action.label} <ExternalLink className="w-3 h-3" aria-hidden />
      </a>}
    </span>
  );
}
