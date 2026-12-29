'use client';

import { useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowLeft, ArrowRight, BookOpen, Building2, Check, ClipboardList, Code2, X } from 'lucide-react';
import Link from 'next/link';
import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import type { CompanionState } from '@/components/companion/companion-avatar';
import { ImportSetup } from '@/components/mcp/import-setup';
import { api } from '@/lib/api';
import { onboardingQuery, readOnboarding } from '@/lib/onboarding';
import { promptHref } from '@/lib/prompt-link';
import type { CompanionAppearance } from '../../../src/shared/companion';
import { firstTasks } from '../../../src/shared/onboarding/first-tasks';
import { buildPlan, defaultModulesFor, MODULES_PICKED, requiredModulesFor } from '../../../src/shared/onboarding/plan';
import { initialAnswers, KEY_PROVIDERS, modelSetupProblem, sectionsFor, storableAnswers, USE_CASES, visibleQuestions } from '../../../src/shared/onboarding/use-cases';
import type { Answers, AnswerValue, OnboardingProgress, OnboardingState, PlanStep, Question, UseCaseId } from '../../../src/shared/onboarding/types';
import { GuideCompanion } from './guide-companion';
import { BlockedAction, PlanRunner, type StepResult, type StepStatus, type VerifiedSetup } from './plan-runner';
import { QuestionField } from './question-field';

type Phase = 'choose' | 'questions' | 'review' | 'run' | 'done';

const USE_CASE_ICONS: Record<UseCaseId, typeof Code2> = {
  development: Code2,
  company: Building2,
  product: ClipboardList,
  research: BookOpen,
};

/** What the companion says when a section comes up: its own voice, one line. */
const SECTION_LINES: Record<string, string> = {
  models: 'First, my brain: which AI model should I think with?',
  areas: 'Should I keep some of your work apart from the rest?',
  chat: 'Where can I reach you when you are away from the screen?',
  media: 'Shall I draw images for you, or talk with you out loud? Skip this if not.',
  dev: 'Now, how you build software. Which coding tools should I use?',
  tools: 'Where do your tickets live?',
  company: 'Tell me about your company, so I know what matters to you.',
  product: 'A few things about your product work.',
  mailbox: 'Which account are your mail and meetings in?',
  research: 'Shall I dig into questions for you?',
};

/** How long a cheer (or a wince) lasts before the companion settles back. */
const FLASH_MS = 1400;

/** A password for a login the guide creates: 16 characters with upper, lower and a digit. */
function newPassword(): string {
  const alphabet = 'ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz23456789';
  // Bytes at or above the last whole multiple of the alphabet are dropped, so every character is equally likely.
  const limit = 256 - (256 % alphabet.length);
  for (;;) {
    let out = '';
    while (out.length < 16) {
      for (const b of crypto.getRandomValues(new Uint8Array(32))) {
        if (b < limit && out.length < 16) out += alphabet[b % alphabet.length];
      }
    }
    if (/[A-Z]/.test(out) && /[a-z]/.test(out) && /\d/.test(out)) return out;
  }
}

/** An answer that adds something (a yes, a choice, one more item) earns a cheer; text being typed does not. */
function isAddition(q: Question, before: AnswerValue | undefined, after: AnswerValue | undefined): boolean {
  if (q.kind === 'yesno') return after === true && before !== true;
  if (q.kind === 'choice') return after !== before && after !== '' && after !== 'none' && after !== 'skip';
  if (q.kind === 'multi') return Array.isArray(after) && after.length > (Array.isArray(before) ? before.length : 0);
  return false;
}

const plural = (n: number, one: string, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

/**
 * The onboarding guide (docs/ONBOARDING.md), hosted by the person's own
 * companion: what will you use Octipus for → a few questions per use case,
 * each saying what is already set up → the companion's plan → it carries it
 * out through the ordinary routes, waiting for the person where only they can
 * act (a sign-in, a chat code). The companion listens while you answer,
 * cheers what you add, works while it sets things up, waits when it needs you
 * and celebrates at the end.
 *
 * On the home page (`variant="home"`) it shows until it is finished or put
 * away; `/onboarding` always shows it, to set up more later.
 */
export function OnboardingGuide({ variant, onDismissed }: { variant: 'home' | 'page' | 'personal'; onDismissed?: () => void }) {
  const queryClient = useQueryClient();
  const personal = variant === 'personal';
  // Set by anything the person does here: from then on the guide stays, even once finished.
  const [engaged, setEngaged] = useState(false);
  // The home page first asks only whether the guide is wanted; the full state read
  // (models, mailbox, channels, CLI tools…) waits until the guide is shown.
  const { data: saved } = useQuery({
    queryKey: ['onboarding', 'progress'],
    queryFn: () => api.get<OnboardingProgress>('/onboarding/progress'),
    enabled: variant === 'home',
    retry: false,
  });
  const hidden = variant === 'home' && Boolean(saved?.dismissed || (saved?.completedAt && !engaged));
  const { data: state, error, isFetching, refetch } = useQuery({
    ...onboardingQuery,
    enabled: variant !== 'home' || (saved !== undefined && !hidden),
  });
  const { data: persona } = useQuery({
    queryKey: ['persona', 'me'],
    queryFn: () => api.get<{ name?: string; appearance?: CompanionAppearance }>('/persona'),
    retry: false,
  });
  const name = persona?.name || 'Octipus';
  const [notice, setNotice] = useState<string | null>(null);
  const [formProblem, setFormProblem] = useState<ReturnType<typeof modelSetupProblem>>(null);
  const [phase, setPhase] = useState<Phase>('choose');
  const [sectionIndex, setSectionIndex] = useState(0);
  const [validatedSections, setValidatedSections] = useState<string[]>([]);
  const [useCases, setUseCases] = useState<UseCaseId[]>([]);
  const [importing, setImporting] = useState(false);
  const [answers, setAnswers] = useState<Answers>({});
  const [plan, setPlan] = useState<PlanStep[]>([]);
  const [outcome, setOutcome] = useState<Record<string, StepResult>>({});
  const [verified, setVerified] = useState<VerifiedSetup | null>(null);
  const [refreshing, setRefreshing] = useState(false);
  const [running, setRunning] = useState<{ title: string; waiting: boolean; done: number } | null>(null);
  const [flash, setFlash] = useState<CompanionState | null>(null);
  const flashTimer = useRef<ReturnType<typeof setTimeout> | null>(null);
  const headingRef = useRef<HTMLHeadingElement>(null);
  const errorRef = useRef<HTMLParagraphElement>(null);
  const loaded = useRef(false);
  /** Receipts for successful writes the summary cannot confirm by name or content. */
  const doneBefore = useRef<Set<string>>(new Set());
  /** The state the plan was last made against (a fresh read after "Try again"). */
  const planState = useRef<OnboardingState | null>(null);
  // New choices need new receipts; generated accounts must never be created twice.
  const invalidateReceipts = () => {
    doneBefore.current = new Set([...doneBefore.current].filter((id) => id.startsWith('login:')));
  };

  /** A short cheer (or wince), then back to what the phase shows. */
  const react = useCallback((mood: CompanionState) => {
    if (flashTimer.current) clearTimeout(flashTimer.current);
    setFlash(mood);
    flashTimer.current = setTimeout(() => setFlash(null), FLASH_MS);
  }, []);
  useEffect(() => () => { if (flashTimer.current) clearTimeout(flashTimer.current); }, []);

  // Pick up where the person left off last time.
  useEffect(() => {
    if (!state || state.isAdmin === personal || loaded.current) return;
    loaded.current = true;
    // eslint-disable-next-line react-hooks/set-state-in-effect -- restore the saved progress once, when the server's answer arrives
    if (state.progress.useCases?.length) setUseCases(state.progress.useCases);
    if (state.progress.answers) setAnswers(state.progress.answers);
  }, [state, personal]);

  // Save the answers as they go (secrets stay in this page only).
  useEffect(() => {
    if (!loaded.current || phase === 'choose' || phase === 'run' || phase === 'done') return;
    const t = setTimeout(() => {
      void api.put('/onboarding/progress', { useCases, answers: storableAnswers(answers) }).then(() => setNotice(null)).catch((err: Error) => setNotice(`Your choices could not be saved: ${err.message}. Keep this page open and try again.`));
    }, 800);
    return () => clearTimeout(t);
  }, [answers, useCases, phase]);

  const basicsOnly = answers._basicsOnly === true;
  const sections = useMemo(() => sectionsFor(useCases, basicsOnly), [useCases, basicsOnly]);
  // Only sections with an actual question belong in the plan navigation.
  const shown = state ? sections.filter((sec) => visibleQuestions(sec, answers, state).length > 0) : [];
  const currentIndex = Math.min(sectionIndex, shown.length - 1);
  const currentSection = shown[currentIndex];
  const view = phase === 'questions' ? currentSection?.id ?? phase : phase;
  const previousView = useRef(view);
  useLayoutEffect(() => {
    const changed = previousView.current !== view;
    previousView.current = view;
    if (formProblem) errorRef.current?.focus();
    else if (changed) headingRef.current?.focus();
  }, [formProblem, view]);

  const onStep = useCallback((step: PlanStep, status: StepStatus, done: number) => {
    if (status === 'running') setRunning({ title: step.title, waiting: false, done });
    else if (status === 'waiting') setRunning({ title: step.title, waiting: true, done });
    else {
      setRunning((prev) => ({ title: prev?.title ?? step.title, waiting: false, done }));
      if (status === 'done' && step.kind !== 'done' && step.kind !== 'verify') react('done');
      if (status === 'failed') react('interrupted');
    }
  }, [react]);

  if (hidden) return null;
  if (error && !state) return variant !== 'home' ? <div className="space-y-2">
    <p role="alert" className="text-sm text-error">Octipus could not load the setup guide. {error.message}</p>
    <button type="button" disabled={isFetching} onClick={() => void refetch()} className="text-sm text-primary underline disabled:opacity-50">
      {isFetching ? 'Checking setup…' : 'Try again'}
    </button>
  </div> : null;
  if (!state) return variant !== 'home' ? <p role="status" className="text-sm text-on-surface-variant">Checking what is already set up…</p> : null;
  if (state.isAdmin === personal) return variant !== 'home' ? <p role="alert" className="text-sm text-error">Your setup access has changed. Sign in again to refresh your access.</p> : null;

  const dismiss = async () => {
    try {
      await api.put('/onboarding/progress', { dismissed: true });
      await queryClient.invalidateQueries({ queryKey: ['onboarding'] });
      onDismissed?.();
    } catch (err) { setNotice(`Could not put the guide away: ${(err as Error).message}`); }
  };

  const toggleUseCase = (id: UseCaseId) => {
    invalidateReceipts();
    const on = useCases.includes(id);
    setEngaged(true);
    setUseCases((prev) => (on ? prev.filter((x) => x !== id) : [...prev, id]));
    // Other use cases bring other modules: the picker starts again from them.
    setAnswers((prev) => ({ ...prev, [MODULES_PICKED]: undefined }));
    if (!on) react('done');
  };

  const start = (basics = false) => {
    invalidateReceipts();
    setEngaged(true);
    setAnswers((prev) => ({ ...initialAnswers(basics ? [] : useCases, state, { ...prev, _basicsOnly: basics }) }));
    if (basics) setUseCases([]);
    setFormProblem(null);
    setSectionIndex(0);
    setValidatedSections([]);
    setPhase('questions');
  };

  const answer = (q: Question, v: AnswerValue | undefined) => {
    if (isAddition(q, answers[q.id], v)) react('done');
    setFormProblem(null);
    setValidatedSections([]);
    invalidateReceipts();
    setAnswers((prev) => ({ ...prev, [q.id]: v, ...(q.id === 'models.provider' ? { 'models.key': '', 'models.modelId': KEY_PROVIDERS.find((p) => p.id === v)?.model ?? '', 'models.verifyModelId': '' } : {}),
      // A key typed for one provider is never stored as another's.
      ...(q.id === 'media.imageProvider' ? { 'media.imageKey': '' } : {}), ...(q.id === 'media.voiceProvider' ? { 'media.voiceKey': '' } : {}) }));
  };

  const replan = (a: Answers, s: OnboardingState) => {
    planState.current = s;
    setPlan(buildPlan(useCases, a, s, { newPassword }).map((st): PlanStep => (st.kind === 'api' && doneBefore.current.has(st.id)
      ? { kind: 'done', id: st.id, title: st.title, detail: st.detail }
      : st)));
  };

  /** Tick or untick a module in the review; the plan follows. */
  const pickModule = (id: string, on: boolean) => {
    invalidateReceipts();
    const current = Array.isArray(answers[MODULES_PICKED]) ? (answers[MODULES_PICKED] as string[]) : defaultModulesFor(useCases, answers, state);
    const next = { ...answers, [MODULES_PICKED]: on ? [...new Set([...current, id])] : current.filter((m) => m !== id) };
    setAnswers(next);
    replan(next, planState.current ?? state);
  };

  const review = () => {
    const problem = modelSetupProblem(answers, state);
    if (problem) { setFormProblem(problem); setSectionIndex(0); return; }
    setFormProblem(null);
    replan(answers, state);
    setPhase('review');
  };

  const begin = () => {
    setOutcome({});
    setVerified(null);
    setRunning(null);
    setPhase('run');
  };

  /** Plan again from current server state and the writes that cannot be confirmed there. */
  const tryAgain = async () => {
    setRefreshing(true);
    let fresh: OnboardingState;
    try {
      fresh = await readOnboarding();
      if (fresh.isAdmin === personal) throw new Error('Your setup access has changed. Sign in again to refresh your access.');
      await queryClient.cancelQueries({ queryKey: ['onboarding'], exact: true });
      queryClient.setQueryData(['onboarding'], fresh);
    } catch (err) { setNotice(`Could not check the current setup: ${(err as Error).message}. Try again when the server is reachable.`); return; }
    finally { setRefreshing(false); }
    replan(answers, fresh);
    setOutcome({});
    setPhase('review');
  };

  const isComplete = (results: Record<string, StepResult>) => plan.every((step) => results[step.id]?.status === 'done');

  const finished = async (results: Record<string, StepResult>) => {
    for (const step of plan) {
      // Remember writes the setup summary cannot confirm before offering any retry path.
      if (step.kind === 'api' && results[step.id]?.status === 'done'
        && (step.id.startsWith('login:') || step.id === 'standing-instructions')) doneBefore.current.add(step.id);
    }
    setOutcome(results);
    setRunning(null);
    setPhase('done');
    const completed = isComplete(results);
    react(completed ? 'done' : 'interrupted');
    // Secrets are spent: clear them from the page.
    setAnswers((prev) => storableAnswers(prev));
    try {
      await api.put('/onboarding/progress', { useCases, answers: storableAnswers(answers), completed });
      setNotice(null);
    } catch (err) { setNotice(`The setup results could not be saved: ${(err as Error).message}. Keep this page open and try again.`); }
    await queryClient.invalidateQueries();
  };

  const retrySaving = async () => {
    try {
      await api.put('/onboarding/progress', { useCases, answers: storableAnswers(answers), ...(phase === 'done' ? { completed: isComplete(outcome) } : {}) });
      setNotice(null);
      await queryClient.invalidateQueries({ queryKey: ['onboarding', 'progress'] });
      headingRef.current?.focus();
    } catch (err) { setNotice(`Your choices could not be saved: ${(err as Error).message}. Keep this page open and try again.`); }
  };

  const shell = (mood: CompanionState, heading: string, line: string, children: React.ReactNode, progress?: { at: number; of: number; label: string }) => (
    <section aria-label={personal ? 'Set up your account' : 'Set up Octipus'} data-testid="onboarding" className="onboarding-guide @container rounded-2xl border border-outline-variant/60 bg-surface-container p-4 sm:p-6 space-y-6 font-sans">
      <header className="flex items-start gap-3">
        <div className="flex-1 min-w-0">
          <GuideCompanion state={flash ?? mood} line={line} name={name} appearance={persona?.appearance} heading={heading} headingRef={headingRef} />
        </div>
        {variant === 'home' && phase !== 'run' && (
          <button type="button" onClick={dismiss} aria-label="Put the setup guide away" className="text-on-surface-variant hover:text-on-surface">
            <X className="w-4 h-4" />
          </button>
        )}
      </header>
      {progress && progress.of > 0 && (
        <div className="space-y-1" aria-label={progress.label}>
          <div className="h-1.5 rounded-full bg-surface-container-high overflow-hidden">
            <div className="h-full rounded-full bg-primary transition-all duration-500" style={{ width: `${Math.round((progress.at / progress.of) * 100)}%` }} />
          </div>
          <p className="text-xs text-on-surface-variant">{progress.label}</p>
        </div>
      )}
      {notice && <p role="alert" className="rounded-lg border border-warning/40 bg-warning/10 p-3 text-sm text-on-surface">{notice}{notice.includes('could not be saved') && <button type="button" onClick={() => void retrySaving()} className="ml-2 font-semibold underline">Retry saving</button>}</p>}
      {children}
    </section>
  );

  if (phase === 'choose') {
    const chosen = USE_CASES.filter((u) => useCases.includes(u.id));
    const line = chosen.length === 0
      ? `Hi, I'm ${name}. Tell me what we'll do together and I'll set myself up for it. Pick everything that fits; nothing here is final.`
      : `${chosen.map((u) => u.title).join(' and ')}, lovely. I'll ask a few questions about ${chosen.length === 1 ? 'it' : 'each'}, then show you my plan before I change anything.`;
    return shell(
      chosen.length ? 'listening' : 'idle',
      personal ? 'What would you like to set up?' : state.progress.completedAt ? 'Shall we set up something else?' : "Let's set up Octipus together",
      line,
      <>
        {!personal && <div className="rounded-xl border border-secondary/30 bg-secondary-container p-4 sm:p-5">
          <p className="text-sm font-semibold text-on-surface">Start with the basics</p>
          <p className="mt-1 text-sm text-on-surface-variant">You only need one AI model to chat and ask for help. Mail, project folders and background work can wait.</p>
          <button type="button" onClick={() => start(true)} className="mt-4 inline-flex items-center gap-1.5 rounded-full bg-primary px-4 py-2 text-sm font-semibold text-on-primary hover:bg-primary-dim focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-primary">Start with the basics <ArrowRight className="h-4 w-4" /></button>
        </div>}
        {!personal && <Link href="/onboarding?view=examples" className="inline-block text-sm font-semibold text-primary underline">Try a sample task in finance, office work or another area</Link>}
        {!personal && <div><h3 className="text-sm font-semibold text-on-surface">Or tailor Octipus to your work</h3><p className="mt-1 text-sm text-on-surface-variant">Optional. Pick what fits; you can add more later.</p></div>}
        <div className="grid gap-3 @lg:grid-cols-2">
          {USE_CASES.map((u) => {
            const on = useCases.includes(u.id);
            const Icon = USE_CASE_ICONS[u.id];
            return (
              <button
                key={u.id}
                type="button"
                role="checkbox"
                aria-checked={on}
                onClick={() => toggleUseCase(u.id)}
                className={`text-left rounded-xl border p-4 transition-colors ${on ? 'border-primary bg-primary-container' : 'border-outline-variant bg-surface-container-low hover:border-primary'}`}
              >
                <span className="flex items-center gap-2 font-semibold text-on-surface">
                  <Icon className={`w-4 h-4 ${on ? 'text-primary' : 'text-on-surface-variant'}`} aria-hidden />
                  {u.title}
                  {on && <Check className="w-4 h-4 text-primary ml-auto" aria-hidden />}
                </span>
                <span className="block mt-1 text-xs text-on-surface-variant">{u.summary}</span>
                {!personal && <span className="block mt-2 text-[11px] text-on-surface-variant">Sets up: {u.sets.join(' · ')}</span>}
              </button>
            );
          })}
        </div>
        {!personal && <p className="text-sm text-on-surface-variant">
          Already using Claude Code, Codex, Cursor or OpenClaw?{' '}
          <button type="button" onClick={() => setImporting(true)} className="text-primary underline">Import your setup</button>
        </p>}
        {!personal && <ImportSetup open={importing} onClose={() => setImporting(false)} />}
        <div className="flex justify-end">
          <button type="button" disabled={useCases.length === 0} onClick={() => start()} className="inline-flex items-center gap-1.5 rounded-full bg-primary px-4 py-2 text-sm font-semibold text-on-primary transition-none! disabled:bg-surface-container-high disabled:text-on-surface-variant">
            Continue <ArrowRight className="w-4 h-4" />
          </button>
        </div>
      </>,
    );
  }

  if (phase === 'questions') {
    const i = currentIndex;
    const section = currentSection;
    const last = i >= shown.length - 1;
    const line = section ? SECTION_LINES[section.id] ?? section.intro : 'Review your choices.';
    const reviewed = shown.filter((sec) => validatedSections.includes(sec.id)).length;
    return shell(
      'listening',
      section?.title ?? 'A few questions',
      line,
      <>
        <nav aria-label="Setup steps" className="flex flex-wrap gap-1.5">
          {shown.map((sec, n) => (
            <button
              key={sec.id}
              type="button"
              onClick={() => { setFormProblem(null); setSectionIndex(n); }}
              aria-current={n === i ? 'step' : undefined}
              className={`rounded-full px-3 py-1 text-xs border ${n === i ? 'border-primary bg-primary/10 text-on-surface' : validatedSections.includes(sec.id) ? 'border-tertiary/40 text-on-surface-variant' : 'border-outline-variant/40 text-on-surface-variant'}`}
            >
              {sec.title}{validatedSections.includes(sec.id) && <><span aria-hidden> ✓</span><span className="sr-only"> reviewed</span></>}
            </button>
          ))}
        </nav>
        {section && (
          <fieldset key={section.id} aria-label={section.title} className="rounded-xl border border-outline-variant/30 p-4 space-y-5" data-section={section.id}>
            {section.id === 'models' && <Readiness state={state} />}
            {visibleQuestions(section, answers, state).map((q) => (
                <QuestionField key={q.id} q={q} value={answers[q.id]} answers={answers} state={state} onChange={(v) => answer(q, v)}
                  error={formProblem?.question === q.id ? formProblem.message : undefined} errorRef={errorRef} />
              ))}
          </fieldset>
        )}
        <div className="flex justify-between">
          <button type="button" onClick={() => { setFormProblem(null); if (i <= 0) setPhase('choose'); else setSectionIndex(i - 1); }} className="inline-flex items-center gap-1.5 text-sm text-on-surface-variant hover:text-on-surface">
            <ArrowLeft className="w-4 h-4" /> Back
          </button>
          <button type="button" onClick={() => {
            const problem = section?.id === 'models' ? modelSetupProblem(answers, state) : null;
            if (problem) { setFormProblem(problem); return; }
            setFormProblem(null);
            if (section) setValidatedSections((old) => [...new Set([...old, section.id])]);
            if (last) review(); else setSectionIndex(i + 1);
          }} className="inline-flex items-center gap-1.5 rounded-full bg-primary px-4 py-2 text-sm font-semibold text-on-primary">
            {last ? 'See my plan' : 'Next'} <ArrowRight className="w-4 h-4" />
          </button>
        </div>
      </>,
      { at: reviewed, of: shown.length, label: `Step ${i + 1} of ${shown.length} · ${plural(reviewed, 'section')} reviewed` },
    );
  }

  if (phase === 'review') {
    const blocked = plan.filter((st) => st.kind === 'blocked');
    const todo = plan.filter((st) => st.kind !== 'done' && st.kind !== 'blocked' && st.kind !== 'verify'
      && (st.id !== 'setup-complete' || blocked.length === 0));
    const found = plan.filter((st) => st.kind === 'done');
    const needsYou = todo.filter((st) => st.kind === 'connect' || st.kind === 'code').length;
    const line = todo.length === 0
      ? 'Review the current setup and any actions still needed.'
      : `Here's my plan: ${plural(todo.length, 'thing')} to do${found.length ? `, and ${plural(found.length, 'thing')} I found already in place` : ''}.` +
        `${needsYou ? ` ${needsYou === 1 ? 'One step needs' : `${needsYou} steps need`} you; I'll say when.` : ''} Nothing changes until you say go.`;
    return shell(
      'waiting',
      'My plan',
      line,
      <>
        {blocked.length > 0 && (
          <ul className="space-y-2 text-sm" aria-label="Needs action">
            {blocked.map((st) => <li key={st.id} data-plan-step={st.id}>
              <span className="font-medium">{st.title}</span>
              <BlockedAction step={st} />
              {st.detail && <p className="text-xs text-on-surface-variant">{st.detail}</p>}
            </li>)}
          </ul>
        )}
        {todo.length > 0 && (
          <ol className="space-y-1.5 list-decimal pl-5 text-sm" aria-label="What the guide will do">
            {todo.map((st) => (
              <li key={st.id} data-plan-step={st.id}>
                <span className="text-on-surface">{st.title}</span>
                {st.kind !== 'api' && <span className="ml-2 text-xs text-warning">needs you</span>}
                {st.detail && <span className="block text-xs text-on-surface-variant">{st.detail}</span>}
              </li>
            ))}
          </ol>
        )}
        {!personal && !basicsOnly && (state.modules?.available?.length ?? 0) > 0 && (
          <ModulePicker
            modules={state.modules.available ?? []}
            enabled={state.modules.enabled}
            required={requiredModulesFor(useCases, answers)}
            picked={Array.isArray(answers[MODULES_PICKED]) ? (answers[MODULES_PICKED] as string[]) : defaultModulesFor(useCases, answers, state)}
            onPick={pickModule}
          />
        )}
        {found.length > 0 && (
          <div>
            <p className="text-sm font-medium">Already set up, left as it is:</p>
            <ul className="mt-1.5 space-y-1 text-sm" aria-label="Already set up">
              {found.map((st) => (
                <li key={st.id} data-plan-step={st.id} className="flex gap-2 text-on-surface-variant">
                  <Check className="w-4 h-4 mt-0.5 text-tertiary shrink-0" aria-hidden />
                  <span>{st.title}{st.detail && <span className="block text-xs">{st.detail}</span>}</span>
                </li>
              ))}
            </ul>
          </div>
        )}
        <div className="flex justify-between">
          <button type="button" onClick={() => setPhase('questions')} className="inline-flex items-center gap-1.5 text-sm text-on-surface-variant hover:text-on-surface">
            <ArrowLeft className="w-4 h-4" /> Change answers
          </button>
          <button type="button" onClick={begin} className="inline-flex items-center gap-1.5 rounded-full bg-primary px-4 py-2 text-sm font-semibold text-on-primary">
            {todo.length ? 'Go, set it up' : 'Recheck setup'} <ArrowRight className="w-4 h-4" />
          </button>
        </div>
      </>,
    );
  }

  if (phase === 'run') {
    const line = running?.waiting ? `Your turn: "${running.title}" needs you. I'll wait right here.`
      : running ? `On it: ${running.title.charAt(0).toLowerCase()}${running.title.slice(1)}…` : 'Here we go…';
    return shell(
      running?.waiting ? 'waiting' : 'working',
      'Setting things up',
      line,
      <PlanRunner steps={plan} onFinished={finished} onStep={onStep} onVerified={setVerified} />,
      { at: running?.done ?? 0, of: plan.length, label: `${running?.done ?? 0} of ${plan.length} done` },
    );
  }

  const failed = Object.values(outcome).filter((r) => r.status === 'failed').length;
  const later = Object.values(outcome).filter((r) => r.status === 'skipped').length;
  const blocked = Object.values(outcome).filter((r) => r.status === 'blocked').length;
  const revealed = plan.filter((s) => s.kind === 'api' && s.reveal && outcome[s.id]?.status === 'done');
  const testStatus = outcome['test:main']?.status;
  let connection = 'Chat connection untested in this run.';
  if (testStatus === 'failed') connection = 'Model connection check failed.';
  if (testStatus === 'done') connection = 'The selected model answered its connection test.';
  if (verified?.chatConnectionChanged) connection = 'The assigned connection changed during setup.';
  const chatAvailable = !personal && verified?.state.models.chatAssigned === true && !verified.chatConnectionChanged && !['failed', 'skipped'].includes(testStatus ?? '');
  const tasks = chatAvailable && verified ? firstTasks(verified.state, useCases) : [];
  const incomplete = failed + later + blocked > 0;
  const remaining = [failed ? plural(failed, 'failed step') : '', later ? plural(later, 'skipped step') : '', blocked ? plural(blocked, 'blocked step') : ''].filter(Boolean).join(', ');
  const line = incomplete ? `Setup needs attention. ${remaining}. Review the steps below and recheck when you’re ready.`
    : 'Your requested setup steps are complete. Check the status below to see what’s available.';
  return shell(
    incomplete ? 'interrupted' : 'done',
    incomplete ? 'Nearly there' : 'Done',
    line,
    <>
      {!personal && verified && <Readiness state={verified.state} connection={connection} searchReady={verified.searchReady} />}
      <ul className="space-y-1 text-sm" aria-label="Setup results">
        {plan.map((step) => {
          const r = outcome[step.id];
          const status = r?.status ?? 'skipped';
          const mark = status === 'done' ? '✓' : status === 'failed' ? '✗' : '–';
          const before = step.kind === 'done';
          return (
            <li key={step.id} data-step={step.id} data-status={status} className="flex gap-2">
              <span aria-hidden className={`w-4 shrink-0 text-center ${status === 'done' ? 'text-tertiary' : status === 'failed' ? 'text-error' : 'text-on-surface-variant'}`}>{mark}</span>
              <span className="min-w-0">
                <span className="sr-only">{status}: </span>
                <span className={before ? 'text-on-surface-variant' : 'text-on-surface'}>{step.title}</span>
                {step.kind === 'blocked' && <><BlockedAction step={step} /><span className="block text-xs text-on-surface-variant">{step.detail}</span></>}
                {r?.message && !before && !(step.kind === 'api' && step.reveal) && <span className="block text-xs text-on-surface-variant">{r.message}</span>}
              </span>
            </li>
          );
        })}
      </ul>
      {revealed.length > 0 && (
        <div className="rounded-lg border border-warning/40 bg-warning/10 p-3 text-xs space-y-1">
          <p className="font-medium">Copy these now; they are not shown again:</p>
          {revealed.map((s) => <p key={s.id} className="font-mono">{(s as { reveal?: string }).reveal}</p>)}
        </div>
      )}
      {tasks.length > 0 && (
        <div>
          <h3 className="text-sm font-semibold text-on-surface">Start with a real task</h3>
          <p className="mt-1 text-xs text-on-surface-variant">Opens a chat with the request filled in. Change it as you like; nothing runs until you send it.</p>
          <ul aria-label="First tasks" className="mt-2 grid gap-2 @lg:grid-cols-2">
            {tasks.map((task) => (
              <li key={task.id}>
                <Link href={promptHref(task.prompt)} className="block h-full rounded-xl border border-outline-variant/40 p-3 hover:border-primary/60">
                  <span className="block text-sm font-semibold text-on-surface">{task.title}</span>
                  <span className="mt-1 block text-xs text-on-surface-variant">{task.prompt}</span>
                </Link>
              </li>
            ))}
          </ul>
        </div>
      )}
      <div className="flex flex-wrap gap-3 text-sm">
        {chatAvailable && <Link href="/chat?new=1" className="rounded-full bg-primary px-4 py-2 font-semibold text-on-primary">{tasks.length > 0 ? 'Ask something else' : 'Try your first chat'}</Link>}
        {personal && <Link href="/onboarding" className="rounded-full bg-primary px-4 py-2 font-semibold text-on-primary">Getting started</Link>}
        {incomplete && <button type="button" disabled={refreshing} onClick={() => { setFormProblem(null); setPhase('questions'); setSectionIndex(0); }} className="rounded-full border border-outline-variant px-4 py-2 disabled:opacity-50">Change answers</button>}
        {incomplete && (
          <button type="button" disabled={refreshing} onClick={() => void tryAgain()} className="rounded-full border border-primary/50 px-4 py-2 text-on-surface disabled:opacity-50">{refreshing ? 'Checking setup…' : 'Finish the rest'}</button>
        )}
        <button type="button" disabled={refreshing} onClick={() => { setEngaged(true); setPhase('choose'); setPlan([]); setUseCases([]); doneBefore.current = new Set(); planState.current = null; }} className="rounded-full border border-outline-variant px-4 py-2 text-on-surface disabled:opacity-50">Set up something else</button>
        {variant === 'home' && <button type="button" onClick={dismiss} className="text-on-surface-variant underline">Close the guide</button>}
      </div>
    </>,
  );
}

function Readiness({ state, connection = 'Chat connection untested in this guide.', searchReady }: { state: OnboardingState; connection?: string; searchReady?: boolean }) {
  const { models, heartbeat } = state;
  return (
    <dl className="grid gap-2 text-xs text-on-surface-variant @lg:grid-cols-2" aria-label="Current readiness">
      <div><dt className="font-semibold text-on-surface">Chat</dt><dd>{models.chatAssigned ? 'Model assigned.' : 'A model is needed.'} {connection}</dd></div>
      {state.isAdmin && <div><dt className="font-semibold text-on-surface">Text lanes</dt><dd>{models.textReady ? 'All five have a primary model.' : 'Some lanes lack a primary model.'} <Link href="/topics" className="underline">Topic assignments</Link></dd></div>}
      <div><dt className="font-semibold text-on-surface">Document search</dt><dd>{searchReady === true ? 'Ready. The self-check passed.' : !models.embeddingReady ? 'Off. An embedding model is needed.' : searchReady === false ? 'Embedding model assigned. The self-check did not pass.' : 'Embedding model assigned. Readiness untested in this guide.'}</dd></div>
      <div><dt className="font-semibold text-on-surface">Background work</dt><dd>{models.backgroundAssigned ? 'Background lane assigned.' : 'Background lane unassigned.'} {heartbeat.serverEnabled ? 'Server heartbeat on.' : 'Server heartbeat off.'}</dd></div>
    </dl>
  );
}

/**
 * The modules this setup turns on (docs/MODULES.md): those the use cases
 * bring are ticked, any other can be added (contacts and records for a
 * one-person business that builds software). One already on stays on: the
 * guide never switches a module off; Settings → Modules does.
 */
function ModulePicker({ modules, enabled, required, picked, onPick }: {
  modules: Array<{ id: string; title: string; description: string; blocked?: string }>;
  enabled: string[];
  /** Needed by the answers (a chat to talk from, the inbox watch): ticked, not to be unticked. */
  required: string[];
  picked: string[];
  onPick: (id: string, on: boolean) => void;
}) {
  return (
    <fieldset data-testid="module-picker">
      <legend className="text-sm font-medium">Modules to turn on</legend>
      <p className="text-xs text-on-surface-variant">Ticked from what you picked. Add or drop any; they can be changed later in Settings → Modules.</p>
      <ul className="mt-1.5 grid gap-1.5 @lg:grid-cols-2 text-sm">
        {modules.map((m) => {
          const on = enabled.includes(m.id);
          const needed = !on && required.includes(m.id);
          const blocked = !on && m.blocked !== undefined;
          const selected = picked.includes(m.id);
          const disabled = on || needed || (blocked && !selected);
          return (
            <li key={m.id}>
              <label className={disabled ? 'flex gap-2 text-on-surface-variant' : 'flex gap-2 cursor-pointer'} title={m.description}>
                <input
                  type="checkbox"
                  className="mt-0.5 accent-primary"
                  checked={on || needed || selected}
                  disabled={disabled}
                  onChange={(e) => onPick(m.id, e.target.checked)}
                  aria-label={m.title}
                />
                <span>
                  {m.title}
                  {on && <span className="ml-1 text-xs">(already on)</span>}
                  {needed && <span className="ml-1 text-xs">(needed for your answers)</span>}
                  {blocked && <span className="block text-xs">{m.blocked}</span>}
                </span>
              </label>
            </li>
          );
        })}
      </ul>
    </fieldset>
  );
}
