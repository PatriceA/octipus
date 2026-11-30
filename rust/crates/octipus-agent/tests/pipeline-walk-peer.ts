/**
 * Node side of tests/pipeline_walk_parity.rs: runs each scenario through the
 * real `PipelineManager` (src/core/agent/pipeline-manager.ts) against the
 * database in DATABASE_URL, with the same boundaries stubbed as
 * src/core/agent/pipeline-loop.test.ts: the stage worker (`spawnWorker`),
 * the approval channel (`requestApproval`) and the replay review on resume
 * (`actionRecovery.reviewPipeline`). Prints one JSON line: per scenario the
 * pipeline id, the worker calls, the questions asked and each human
 * question's approval title, options and form fields. The Rust test reads
 * every persisted effect (rows, checkpoints, edges) from the database itself.
 *
 *   pipeline-walk-peer.ts '<json {userId, sessionId, templates, scenarios}>'
 *
 * Deleted with src/ in phase 6 (the parity it checks ends there).
 */
import { closeDb, executeRaw, initializeDb } from '@/db/postgres';

interface Answer { approved: boolean; response?: string; reason?: string }
interface Scenario {
  name: string;
  template: string;
  /** Stage name → replies in order; the last repeats. */
  replies: Record<string, string[]>;
  /** Stage name → call indexes (per stage, 0-based) that break the stage contract. */
  contractFail?: Record<string, number[]>;
  /** Stage name → call index at which the worker stops the pipeline. */
  stopAt?: Record<string, number>;
  /** Who stops at `stopAt`; absent = a system stop. */
  stopActor?: { userId: string; event: string };
  /** Stage name → call index at which the worker requests a pause. */
  pauseAt?: Record<string, number>;
  answers: Answer[];
  attended?: boolean;
  /** Resume after the first run ends, this many times. */
  resumes?: number;
}
interface Call { stage: string; item: string | null; feedback: boolean; contract: boolean; repair: boolean }

const input = JSON.parse(process.argv[2]) as { userId: string; sessionId: string; templates: Record<string, unknown[]>; scenarios: Scenario[] };
await initializeDb();
try {
  for (const [name, steps] of Object.entries(input.templates)) {
    await executeRaw(`INSERT INTO pipeline_templates (user_id, name, is_preset, steps)
      VALUES (NULL, '${name}', true, '${JSON.stringify(steps).replace(/'/g, "''")}'::jsonb)`);
  }
  const { PipelineManager } = await import('@/core/agent/pipeline-manager');
  const { getAgentService } = await import('@/core/agent/index');
  const { pipelineRepository } = await import('@/db/repositories/pipeline-repository');
  const { actionRecovery } = await import('@/core/action-recovery');
  const manager = new PipelineManager();
  const service = getAgentService() as unknown as Record<string, unknown>;
  (actionRecovery as unknown as Record<string, unknown>).reviewPipeline = async () => {};

  let scenario: Scenario;
  let calls: Call[];
  let asks: string[];
  let questions: unknown[];
  let fields: unknown;
  let answers: Answer[];
  const perStage = new Map<string, number>();

  // `human_input_required` carries the form fields; pass every event through.
  const emit = (service.emit as (e: { type: string; data?: { event?: string; fields?: unknown } }) => void).bind(service);
  service.emit = (e: { type: string; data?: { event?: string; fields?: unknown } }) => {
    if (e.type === 'pipeline_event' && e.data?.event === 'human_input_required') fields = e.data.fields;
    return emit(e);
  };
  service.requestApproval = async (summary: string, question: string, _ctx: unknown, options?: string[], kind?: string) => {
    if (kind === 'question') questions.push({ title: summary, question, options: options ?? null, fields });
    asks.push(kind === 'question' ? 'human' : options?.includes('Continue Anyway') ? 'qa_escalation'
      : options?.includes('Skip') ? 'step' : 'plan');
    return answers.shift() ?? { approved: false, response: 'Abort Pipeline' };
  };
  service.spawnWorker = async (_role: string, text: string, _stageContext: string, context: { stageName?: string; metadata?: Record<string, unknown> },
    options?: { onCounters?: (c: unknown) => void }) => {
    const stage = context.stageName ?? '';
    const pipelineId = String(context.metadata?.pipelineId);
    const n = perStage.get(stage) ?? 0;
    perStage.set(stage, n + 1);
    calls.push({
      stage,
      item: /CURRENT PLAN ITEM \(#\d+\): ([^\n]*)/.exec(text)?.[1] ?? null,
      feedback: text.startsWith('Previous attempt had issues:'),
      contract: text.includes('Previous attempt failed its stage contract'),
      repair: text.includes('Your audit REPORT below was rejected'),
    });
    if (scenario.stopAt?.[stage] === n) await manager.stop(pipelineId, scenario.stopActor);
    if (scenario.pauseAt?.[stage] === n) await manager.pause(pipelineId);
    const broken = scenario.contractFail?.[stage]?.includes(n);
    options?.onCounters?.({ filesChanged: 0, commandsRun: broken ? 0 : 1, toolCalls: 1, toolErrors: 0, approvalsRequired: 0,
      approvalsDenied: 0, autoApproved: 0, permissionDenials: 0, byName: {} });
    if (stage === 'Plan') {
      if ((await pipelineRepository.getPlanItems(pipelineId)).length) return 'retained existing plan';
      await pipelineRepository.addPlanItems([
        { pipelineId, ordinal: 0, title: 'item one' },
        { pipelineId, ordinal: 1, title: 'item two' },
      ]);
      return 'planned 2 items';
    }
    const scripted = scenario.replies[stage];
    if (!scripted?.length) return `${stage} ok`;
    return scripted.length > 1 ? scripted.shift() : scripted[0];
  };

  const out = [];
  for (const s of input.scenarios) {
    scenario = structuredClone(s);
    calls = [];
    asks = [];
    questions = [];
    answers = scenario.answers;
    perStage.clear();
    const context = { userId: input.userId, sessionId: input.sessionId, agentId: 'orch-parity',
      ...(s.attended === undefined ? {} : { attended: s.attended }) };
    const { pipelineId } = await manager.createAndRun('orch-parity', input.sessionId, input.userId, s.name, s.template, `parity ${s.name}`,
      context as never);
    // What each run (the first and every resume) left saved, before the next.
    const snapshots: unknown[] = [];
    const snapshot = async () => {
      const p = await manager.getPipeline(pipelineId);
      const nodes = (await pipelineRepository.getNodes(pipelineId)).sort((a, b) => a.ordinal - b.ordinal);
      const items = (await pipelineRepository.getPlanItems(pipelineId)).sort((a, b) => a.ordinal - b.ordinal);
      snapshots.push({
        status: p?.status, summaryHead: (p?.summary ?? '').split('\n')[0], asks: asks.length, calls: calls.length,
        nodes: nodes.map(n => [n.name, n.visits, n.status]), items: items.map(i => [i.title, i.status]),
      });
    };
    await snapshot();
    for (let i = 0; i < (s.resumes ?? 0); i++) {
      await manager.resume(pipelineId);
      await snapshot();
    }
    out.push({ name: s.name, pipelineId, calls, asks, questions, snapshots });
  }
  console.log(JSON.stringify(out));
} finally {
  await closeDb();
}
